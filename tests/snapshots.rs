use archive_search::{
    disk as scan,
    snapshots::{Row, Sort, Store},
};
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("where-space-{}-{nanos}", std::process::id()));
        fs::create_dir(&path).unwrap();
        fs::create_dir(path.join("scan")).unwrap();
        fs::create_dir(path.join("data")).unwrap();
        Self(path)
    }

    fn root(&self) -> PathBuf {
        self.0.join("scan")
    }

    fn database(&self) -> PathBuf {
        self.0.join("data/test.sqlite")
    }

    fn write(&self, name: &str, bytes: usize) {
        let file = self.root().join(name);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, vec![42; bytes]).unwrap();
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn row<'a>(rows: &'a [Row], path: &str) -> &'a Row {
    rows.iter().find(|row| row.path == Path::new(path)).unwrap()
}

#[test]
fn first_scan_add_remove_resize_and_sort() {
    let fixture = Fixture::new();
    fixture.write("projects/large.bin", 48 * 1024);
    fixture.write("media/removed.bin", 128 * 1024);
    fixture.write("media/kept.bin", 12 * 1024);
    fs::hard_link(
        fixture.root().join("media/kept.bin"),
        fixture.root().join("media/link.bin"),
    )
    .unwrap();
    symlink(
        fixture.root().join("media"),
        fixture.root().join("shortcut"),
    )
    .unwrap();
    let mut store = Store::open(&fixture.database()).unwrap();
    let id = store
        .add_source(&fixture.root(), &fixture.database())
        .unwrap();
    let source = store.sources().unwrap().remove(0);
    let flag = AtomicBool::new(false);

    assert_eq!(store.scan(&source, None, &flag, |_| {}).unwrap().skipped, 0);
    let snaps = store.snapshots(id).unwrap();
    let initial = snaps.current.unwrap();
    assert!(snaps.previous.is_none());
    let roots = store
        .rows(initial.id, None, Some(Path::new("")), Sort::Size, 0)
        .unwrap();
    assert_eq!(roots[0].path, Path::new("media"));
    assert!(roots.iter().all(|row| row.directory));
    let top_files = store.rows(initial.id, None, None, Sort::Size, 0).unwrap();
    assert_eq!(top_files[0].path, Path::new("media/removed.bin"));
    assert_eq!(row(&top_files, "media/link.bin").now, Some(0));
    let disk = scan::space(&source.path, &source.fingerprint).unwrap();
    assert!(disk.total > initial.bytes as u64);
    assert!(disk.total >= disk.available);

    fixture.write("projects/large.bin", 256 * 1024);
    fixture.write("projects/added.bin", 96 * 1024);
    fs::remove_file(fixture.root().join("media/removed.bin")).unwrap();
    store.scan(&source, None, &flag, |_| {}).unwrap();
    let snaps = store.snapshots(id).unwrap();
    let current = snaps.current.unwrap();
    assert!(current.date >= initial.date);
    assert_eq!(snaps.previous.unwrap().id, initial.id);
    let roots = store
        .rows(
            current.id,
            Some(initial.id),
            Some(Path::new("")),
            Sort::Growth,
            0,
        )
        .unwrap();
    assert_eq!(roots[0].path, Path::new("projects"));
    assert!(row(&roots, "projects").delta() > 0);
    assert!(row(&roots, "media").delta() < 0);
    let files = store
        .rows(current.id, Some(initial.id), None, Sort::Change, 0)
        .unwrap();
    assert_eq!(files[0].path, Path::new("projects/large.bin"));
    assert_eq!(row(&files, "projects/added.bin").old, None);
    assert_eq!(row(&files, "media/removed.bin").now, None);
    assert_eq!(row(&files, "media/kept.bin").delta(), 0);
    let biggest_loss = store
        .rows(current.id, Some(initial.id), None, Sort::Shrinkage, 0)
        .unwrap();
    assert_eq!(biggest_loss[0].path, Path::new("media/removed.bin"));
    assert_eq!(
        scan::reveal(
            &source.path,
            Path::new("media/removed.bin"),
            &source.fingerprint
        )
        .unwrap(),
        fixture.root().join("media"),
    );
}

#[test]
fn cancellation_offline_and_independent_nested_sources() {
    let fixture = Fixture::new();
    fixture.write("subdir/file", 4096);
    let mut store = Store::open(&fixture.database()).unwrap();
    let id = store
        .add_source(&fixture.root(), &fixture.database())
        .unwrap();
    assert!(
        store
            .add_source(&fixture.root().join("subdir"), &fixture.database())
            .is_ok()
    );
    let sibling = fixture.0.join("other-drive");
    fs::create_dir(&sibling).unwrap();
    assert!(store.add_source(&sibling, &fixture.database()).is_ok());
    let source = store
        .sources()
        .unwrap()
        .into_iter()
        .find(|source| source.id == id)
        .unwrap();
    let flag = AtomicBool::new(false);
    store.scan(&source, None, &flag, |_| {}).unwrap();
    let baseline = store.snapshots(id).unwrap().current.unwrap().id;
    for i in 0..400 {
        fixture.write(&format!("subdir/{i}"), 4096);
    }
    assert!(
        store
            .scan(&source, None, &flag, |progress| {
                if progress.items >= 128 {
                    flag.store(true, Ordering::Relaxed);
                }
            })
            .is_err()
    );
    assert!(flag.load(Ordering::Relaxed));
    assert_eq!(store.snapshots(id).unwrap().current.unwrap().id, baseline);
    assert!(store.snapshots(id).unwrap().partial.is_none());

    flag.store(false, Ordering::Relaxed);
    fs::rename(fixture.root(), fixture.0.join("unplugged")).unwrap();
    assert!(store.scan(&source, None, &flag, |_| {}).is_err());
    fs::create_dir(fixture.root()).unwrap();
    assert!(store.scan(&source, None, &flag, |_| {}).is_err());
    assert!(scan::space(&source.path, &source.fingerprint).is_err());
    let snaps = store.snapshots(id).unwrap();
    assert_eq!(snaps.current.unwrap().id, baseline);
    assert!(snaps.previous.is_none());
    assert!(snaps.partial.is_none());
}

#[test]
fn unreadable_subtree_never_replaces_success() {
    assert_ne!(
        unsafe { libc::geteuid() },
        0,
        "run this test as an ordinary user"
    );
    let fixture = Fixture::new();
    fixture.write("secret/big.bin", 32 * 1024);
    fixture.write("visible/file.bin", 8 * 1024);
    let mut store = Store::open(&fixture.database()).unwrap();
    let id = store
        .add_source(&fixture.root(), &fixture.database())
        .unwrap();
    let source = store.sources().unwrap().remove(0);
    let flag = AtomicBool::new(false);
    store.scan(&source, None, &flag, |_| {}).unwrap();
    let baseline = store.snapshots(id).unwrap().current.unwrap().id;

    let blocked = fixture.root().join("secret");
    fixture.write("visible/file.bin", 24 * 1024);
    fs::set_permissions(&blocked, fs::Permissions::from_mode(0o0)).unwrap();
    let incomplete = store.scan(&source, None, &flag, |_| {});
    fs::set_permissions(&blocked, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(incomplete.unwrap().skipped, 1);
    let snaps = store.snapshots(id).unwrap();
    assert_eq!(snaps.current.unwrap().id, baseline);
    let partial = snaps.partial.unwrap();
    assert_eq!(partial.skipped, 1);
    let log = store.report(partial.id).unwrap().unwrap();
    assert!(log.contains("Нет доступа: 1") && log.contains("Ошибок: 0") && log.contains("secret"));
    assert!(partial.issue.unwrap().contains("secret"));
    let files = store
        .rows(partial.id, Some(baseline), None, Sort::Change, 0)
        .unwrap();
    assert!(
        files
            .iter()
            .all(|file| file.path != Path::new("secret/big.bin"))
    );
    let visible = row(&files, "visible/file.bin");
    assert!(visible.certain && visible.delta() > 0);
    let folders = store
        .rows(
            partial.id,
            Some(baseline),
            Some(Path::new("")),
            Sort::Change,
            0,
        )
        .unwrap();
    assert!(!row(&folders, "secret").certain);

    fs::remove_file(blocked.join("big.bin")).unwrap();
    store.scan(&source, None, &flag, |_| {}).unwrap();
    let snaps = store.snapshots(id).unwrap();
    assert!(snaps.partial.is_none());
    assert_eq!(snaps.previous.unwrap().id, baseline);
    let files = store
        .rows(
            snaps.current.unwrap().id,
            Some(baseline),
            None,
            Sort::Change,
            0,
        )
        .unwrap();
    assert_eq!(row(&files, "secret/big.bin").now, None);
}

#[test]
#[ignore = "mount fixture: see README"]
fn separate_mounted_sources_and_live_disconnect() {
    let root = PathBuf::from(std::env::var_os("WHERE_SPACE_TEST_MOUNT").unwrap());
    let nested = root.join("other");
    let fixture = Fixture::new();
    let mut store = Store::open(&fixture.database()).unwrap();
    let primary = store.add_source(&root, &fixture.database()).unwrap();
    let secondary = store.add_source(&nested, &fixture.database()).unwrap();
    assert!(
        scan::disks()
            .unwrap()
            .iter()
            .all(|disk| disk.path.is_absolute())
    );
    fs::write(root.join("primary.bin"), vec![1; 4096]).unwrap();
    fs::write(nested.join("secondary.bin"), vec![1; 4096]).unwrap();
    let sources = store.sources().unwrap();
    let first = sources.iter().find(|source| source.id == primary).unwrap();
    let second = sources
        .iter()
        .find(|source| source.id == secondary)
        .unwrap();
    let flag = AtomicBool::new(false);
    store.scan(first, None, &flag, |_| {}).unwrap();
    store.scan(second, None, &flag, |_| {}).unwrap();
    let first_id = store.snapshots(primary).unwrap().current.unwrap().id;
    let second_id = store.snapshots(secondary).unwrap().current.unwrap().id;
    let files = store.rows(first_id, None, None, Sort::Size, 0).unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].path, Path::new("primary.bin"));
    let files = store.rows(second_id, None, None, Sort::Size, 0).unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].path, Path::new("secondary.bin"));

    for i in 0..200 {
        fs::write(nested.join(i.to_string()), [1]).unwrap();
    }
    let mut detached = false;
    assert!(
        store
            .scan(second, None, &flag, |progress| {
                if progress.items >= 128 && !detached {
                    let status = std::process::Command::new("umount")
                        .arg("-l")
                        .arg(&nested)
                        .status()
                        .unwrap();
                    assert!(status.success());
                    detached = true;
                }
            })
            .is_err()
    );
    assert!(detached);
    assert_eq!(
        store.snapshots(secondary).unwrap().current.unwrap().id,
        second_id
    );
    assert!(store.snapshots(secondary).unwrap().previous.is_none());
}

#[test]
fn two_partial_scans_only_compare_covered_entries() {
    assert_ne!(
        unsafe { libc::geteuid() },
        0,
        "run this test as an ordinary user"
    );
    let fixture = Fixture::new();
    fixture.write("hidden/shared.bin", 32 * 1024);
    fixture.write("readable/changed.bin", 16 * 1024);
    fs::hard_link(
        fixture.root().join("hidden/shared.bin"),
        fixture.root().join("readable/shared.bin"),
    )
    .unwrap();
    let hidden = fixture.root().join("hidden");
    let mut store = Store::open(&fixture.database()).unwrap();
    let id = store
        .add_source(&fixture.root(), &fixture.database())
        .unwrap();
    let source = store.sources().unwrap().remove(0);
    let flag = AtomicBool::new(false);

    fs::set_permissions(&hidden, fs::Permissions::from_mode(0o0)).unwrap();
    let first = store.scan(&source, None, &flag, |_| {});
    fixture.write("readable/changed.bin", 24 * 1024);
    let second = store.scan(&source, None, &flag, |_| {});
    fs::set_permissions(&hidden, fs::Permissions::from_mode(0o700)).unwrap();

    assert_eq!(first.unwrap().skipped, 1);
    assert_eq!(second.unwrap().skipped, 1);
    let provided = store.snapshots(id).unwrap();
    assert!(provided.current.is_none());
    let files = store
        .rows(
            provided.partial.unwrap().id,
            Some(provided.previous_partial.unwrap().id),
            None,
            Sort::Change,
            0,
        )
        .unwrap();
    assert_eq!(files[0].path, Path::new("readable/changed.bin"));
    assert!(files[0].certain && files[0].delta() > 0);
    assert!(!row(&files, "readable/shared.bin").certain);
}

#[test]
fn imports_old_snapshots_once_and_filters_beyond_the_first_page() -> anyhow::Result<()> {
    use anyhow::Error;
    use archive_search::{catalog, initialize, sources};
    let fixture = Fixture::new();
    let old = fixture.database();
    let mut store = Store::open(&old).map_err(Error::from_boxed)?;
    for i in 0..305 {
        fixture.write(&format!("docs/{i}.txt"), 8192);
    }
    fixture.write("2025/Отчёт.PDF", 64);
    let id = store
        .add_source(&fixture.root(), &old)
        .map_err(Error::from_boxed)?;
    let source = store
        .source(&fixture.root())
        .map_err(Error::from_boxed)?
        .unwrap();
    store
        .scan(&source, None, &AtomicBool::new(false), |_| {})
        .map_err(Error::from_boxed)?;
    let data = fixture.0.join("merged");
    fs::create_dir(&data)?;
    let archive_db = data.join("index.sqlite");
    let target = data.join("snapshots.sqlite");
    let candidates = vec![old.clone()];
    let mut index = initialize(&archive_db)?;
    let (imported, warning) =
        catalog::open_snapshots_with_warning(&mut index, &target, &candidates)?;
    assert!(warning.is_none());
    let latest = imported
        .snapshots(id)
        .map_err(Error::from_boxed)?
        .current
        .unwrap();
    let rows = imported
        .filtered_rows(latest.id, None, None, Sort::Size, 0, "отчет *.pdf 2025")
        .map_err(Error::from_boxed)?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].path, Path::new("2025/Отчёт.PDF"));
    let mut reader = Store::reader(&target).map_err(Error::from_boxed)?;
    reader.cancel_when(|| true)?;
    let interrupted = reader.filtered_rows(latest.id, None, None, Sort::Size, 0, "*.txt");
    let error = interrupted.unwrap_err();
    assert_eq!(
        error
            .downcast_ref::<rusqlite::Error>()
            .unwrap()
            .sqlite_error_code(),
        Some(rusqlite::ErrorCode::OperationInterrupted)
    );
    reader.cancel_when(|| false)?;
    assert!(
        !reader
            .filtered_rows(latest.id, None, None, Sort::Size, 0, "*.txt")
            .unwrap()
            .is_empty()
    );
    let shared = sources(&index)?;
    assert_eq!(shared.len(), 1);
    catalog::remove_source(&index, shared[0].id)?;
    drop(index);
    drop(imported);
    let mut index = initialize(&archive_db)?;
    let merged = catalog::open_snapshots(&mut index, &target, &candidates)?;
    assert!(sources(&index)?.is_empty());
    assert!(merged.sources().map_err(Error::from_boxed)?.is_empty());
    assert!(
        store
            .snapshots(id)
            .map_err(Error::from_boxed)?
            .current
            .is_some()
    );
    Ok(())
}

#[test]
fn broken_history_does_not_prevent_search_or_new_snapshots() -> anyhow::Result<()> {
    use archive_search::{add_source, catalog, initialize};
    let fixture = Fixture::new();
    let old = fixture.database();
    fs::write(&old, b"corrupt")?;
    let target = old.with_file_name("new.sqlite");
    let mut index = initialize(&old.with_file_name("index.sqlite"))?;
    let id = add_source(&index, fixture.root().to_str().unwrap())?;
    let (store, warning) =
        catalog::open_snapshots_with_warning(&mut index, &target, std::slice::from_ref(&old))?;
    assert!(warning.is_some());
    assert_eq!(fs::read(old)?, b"corrupt");
    assert!(store.add_source(&fixture.root(), &target).is_ok());
    catalog::remove_source(&index, id)?;
    assert!(store.sources().unwrap().is_empty());
    Ok(())
}

#[test]
fn excluded_paths_change_snapshot_scope_without_creating_errors() {
    use archive_search::report::Rules;
    let fixture = Fixture::new();
    fixture.write("a/cache/skipped.bin", 8192);
    fixture.write("b/cache/keep.bin", 8192);
    fixture.write("a/ignore/old.zip", 8192);
    let root = fixture.root();
    let mut db = Store::open(&fixture.database()).unwrap();
    let id = db.add_source(&root, &fixture.database()).unwrap();
    let source = db.source(&root).unwrap().unwrap();
    let flag = AtomicBool::new(false);
    let full = db.scan(&source, None, &flag, |_| {}).unwrap();
    let path = root.join("a/cache");
    let rules = Rules::parse(&root, &format!("ignore\n{}", path.display())).unwrap();
    let other = Rules::parse(&root, &format!("{}\nignore\nignore", path.display())).unwrap();
    assert_eq!(rules.scope(), other.scope());
    let filtered = db
        .scan_with_rules(&source, None, &rules, &flag, |_| {})
        .unwrap();
    assert_ne!(filtered.scope, full.scope);
    assert_eq!(filtered.stats.excluded, 2);
    assert_eq!(filtered.skipped, 0);
    let snap = db.snapshots(id).unwrap().current.unwrap();
    let rows = db.rows(snap.id, None, None, Sort::Size, 0).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].path, Path::new("b/cache/keep.bin"));
    assert!(
        db.report(snap.id)
            .unwrap()
            .unwrap()
            .contains("Исключено по правилам: 2")
    );
}
