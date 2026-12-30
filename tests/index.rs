use anyhow::Result;
use archive_search::{
    OFFLINE, ONLINE, PARTIAL, add_source, database, extract, initialize, scan, search,
};
use std::fs::{self, File};
use std::io::Write;
use std::path::Path;
use tempfile::tempdir;
use zip::write::SimpleFileOptions;

fn write_zip(dest: &Path, files: &[(&str, &str)]) -> Result<()> {
    let mut zip = zip::ZipWriter::new(File::create(dest)?);
    for (path, content) in files {
        let options =
            SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        zip.start_file(*path, options)?;
        zip.write_all(content.as_bytes())?;
    }
    zip.finish()?;
    Ok(())
}

#[test]
fn searches_sources_updates_changes_and_retains_offline_results() -> Result<()> {
    let temp = tempdir()?;
    let local = temp.path().join("local");
    let remote = temp.path().join("server");
    let disconnected = temp.path().join("disconnected");
    fs::create_dir(&local)?;
    fs::create_dir(&remote)?;
    let first = local.join("one.ZIP");
    let second = remote.join("two.zip");
    write_zip(
        &first,
        &[("Папка/ОТЧЁТ.txt", "local"), ("other/%data.txt", "other")],
    )?;
    write_zip(&second, &[("Финансы/отчёт.txt", "remote")])?;

    let path = temp.path().join("index.sqlite3");
    let heartbeat = temp.path().join("heartbeat");
    let mut db = initialize(&path)?;
    let local_id = add_source(&db, local.to_str().unwrap())?;
    let remote_id = add_source(&db, remote.to_str().unwrap())?;
    scan(&mut db, local_id, None, &heartbeat)?;
    scan(&mut db, remote_id, None, &heartbeat)?;
    assert_eq!(search(&db, "отчёт", 0)?.0.len(), 2);
    assert_eq!(search(&db, "папка\\ОТЧЁТ", 0)?.0[0].archive, first);
    assert_eq!(search(&db, "%", 0)?.0.len(), 1);

    let hit = search(&db, "финансы", 0)?.0.remove(0);
    let output = temp.path().join("selected.txt");
    extract(
        Path::new(&hit.archive),
        hit.ordinal,
        &hit.member,
        &hit.stamp,
        None,
        &output,
    )?;
    assert_eq!(fs::read_to_string(&output)?, "remote");

    fs::rename(&remote, &disconnected)?;
    scan(&mut db, remote_id, None, &heartbeat)?;
    drop(db);
    db = database(&path)?;
    let states: Vec<_> = search(&db, "отчёт", 0)?
        .0
        .iter()
        .map(|hit| hit.state)
        .collect();
    assert_eq!(states, vec![ONLINE, OFFLINE]);

    fs::rename(&disconnected, &remote)?;
    write_zip(&second, &[("Архив/\"новый\".txt", "updated")])?;
    write_zip(
        &remote.join("created.zip"),
        &[("Папка/Новый файл.txt", "fresh")],
    )?;
    scan(&mut db, remote_id, None, &heartbeat)?;
    let hits = search(&db, "новый", 0)?.0;
    assert_eq!(hits.len(), 2);
    assert!(hits.iter().all(|hit| hit.state == ONLINE));
    assert_eq!(search(&db, "\"новый\"", 0)?.0.len(), 1);
    assert_eq!(search(&db, "отчёт", 0)?.0.len(), 1);
    let stale_output = temp.path().join("stale.txt");
    assert!(
        extract(
            Path::new(&hit.archive),
            hit.ordinal,
            &hit.member,
            &hit.stamp,
            None,
            &stale_output
        )
        .is_err()
    );
    assert!(!stale_output.exists());

    fs::write(&second, b"invalid zip")?;
    scan(&mut db, remote_id, None, &heartbeat)?;
    assert_eq!(search(&db, "\"новый\"", 0)?.0[0].state, PARTIAL);

    fs::remove_file(first)?;
    scan(&mut db, local_id, None, &heartbeat)?;
    assert!(search(&db, "отчёт", 0)?.0.is_empty());
    db.execute("DELETE FROM sources WHERE id=?", [remote_id])?;
    assert!(search(&db, "новый", 0)?.0.is_empty());
    Ok(())
}

#[test]
fn handles_overlapping_sources_and_extracts_only_selected_member() -> Result<()> {
    let temp = tempdir()?;
    let source = temp.path().join("source");
    let nested = source.join("nested");
    fs::create_dir_all(&nested)?;
    let archive = nested.join("test.zip");
    write_zip(
        &archive,
        &[
            ("../../outside.txt", "chosen"),
            ("sub/untouched.txt", "second"),
        ],
    )?;

    let mut db = initialize(&temp.path().join("index.sqlite3"))?;
    let heartbeat = temp.path().join("heartbeat");
    for source in [&source, &nested] {
        let id = add_source(&db, source.to_str().unwrap())?;
        scan(&mut db, id, None, &heartbeat)?;
    }
    let hits = search(&db, "outside", 0)?.0;
    assert_eq!(hits.len(), 1);
    let hit = &hits[0];
    let destination = temp
        .path()
        .join(archive_search::member_basename(&hit.member));
    extract(
        &archive,
        hit.ordinal,
        &hit.member,
        &hit.stamp,
        None,
        &destination,
    )?;
    assert_eq!(fs::read_to_string(&destination)?, "chosen");
    assert!(!temp.path().join("untouched.txt").exists());
    assert!(
        extract(
            &archive,
            hit.ordinal,
            &hit.member,
            &hit.stamp,
            None,
            &destination
        )
        .is_err()
    );
    assert_eq!(fs::read_to_string(destination)?, "chosen");
    Ok(())
}

#[test]
#[ignore = "requires a private mount namespace with permission to mount tmpfs"]
fn retains_index_after_real_unmount() -> Result<()> {
    use std::process::Command;

    let temp = tempdir()?;
    let point = temp.path().join("mounted");
    fs::create_dir(&point)?;
    assert!(
        Command::new("mount")
            .args(["-t", "tmpfs", "tmpfs"])
            .arg(&point)
            .status()?
            .success()
    );
    write_zip(
        &point.join("mounted.zip"),
        &[("monthly-report.txt", "from mount")],
    )?;
    let mut db = initialize(&temp.path().join("index.sqlite3"))?;
    let id = add_source(&db, point.to_str().unwrap())?;
    let heartbeat = temp.path().join("heartbeat");
    scan(&mut db, id, None, &heartbeat)?;
    assert_eq!(search(&db, "monthly", 0)?.0[0].state, ONLINE);

    assert!(Command::new("umount").arg(&point).status()?.success());
    assert!(point.is_dir());
    assert!(archive_search::mark_unmounted(&db)?);
    scan(&mut db, id, None, &heartbeat)?;
    assert_eq!(search(&db, "monthly", 0)?.0[0].state, OFFLINE);
    Ok(())
}

#[test]
fn ranks_names_and_combines_words_extensions_and_scopes() -> Result<()> {
    use archive_search::{SearchScope, search_scoped};
    let tmp = tempdir()?;
    let one = tmp.path().join("one");
    let two = tmp.path().join("two");
    fs::create_dir(&one)?;
    fs::create_dir(&two)?;
    let first = one.join("Счета.zip");
    let second = two.join("другие.zip");
    write_zip(
        &first,
        &[
            ("2025/ОТЧЁТ.PDF", "a"),
            ("2025/черновой отчёт.pdf", "b"),
            ("2025/отчёт.txt", "c"),
            ("2024/отчёт.pdf", "d"),
            ("отчёт/2025/скан.pdf", "e"),
        ],
    )?;
    write_zip(&second, &[("2025/отчет.pdf", "f")])?;
    let mut db = initialize(&tmp.path().join("index.sqlite"))?;
    let sid = add_source(&db, one.to_str().unwrap())?;
    let other = add_source(&db, two.to_str().unwrap())?;
    for id in [sid, other] {
        scan(&mut db, id, None, &tmp.path().join("heartbeat"))?;
    }
    let scope = SearchScope {
        source: Some(sid),
        archive: None,
        ..Default::default()
    };
    let hits = search_scoped(&db, "отчет *.pdf 2025", &scope, 0)?.0;
    assert_eq!(hits.len(), 3);
    assert_eq!(hits[0].member, "2025/ОТЧЁТ.PDF");
    assert_eq!(hits[2].member, "отчёт/2025/скан.pdf");
    assert_eq!(search(&db, "*.pDf 2025 счетА", 0)?.0.len(), 3);
    let archive = SearchScope {
        source: Some(sid),
        archive: Some(first.clone()),
        ..Default::default()
    };
    assert_eq!(search_scoped(&db, "", &archive, 0)?.0.len(), 5);
    assert_eq!(search_scoped(&db, "*.txt", &archive, 0)?.0.len(), 1);
    assert_eq!(search(&db, "%_", 0)?.0.len(), 0);
    Ok(())
}

#[test]
fn old_index_normalizes_yo_before_searching_without_a_rescan() -> Result<()> {
    let tmp = tempdir()?;
    let path = tmp.path().join("index.sqlite");
    let db = initialize(&path)?;
    db.execute_batch(
        "PRAGMA user_version=0;
        INSERT INTO sources(id,path,state) VALUES (1,'/unmounted',2);
        INSERT INTO archives(id,source,path,stamp) VALUES (1,1,'/unmounted/one.zip','stamp');
        INSERT INTO entries(archive,ordinal,path,folded) VALUES (1,0,'Отчёт.pdf','отчёт.pdf');",
    )?;
    drop(db);
    let db = initialize(&path)?;
    let hits = search(&db, "отчет", 0)?.0;
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].state, OFFLINE);
    assert_eq!(hits[0].member, "Отчёт.pdf");
    Ok(())
}

#[test]
fn partial_scan_only_preserves_unreadable_subtree() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempdir()?;
    let root = temp.path().join("root");
    let hidden = root.join("private");
    fs::create_dir_all(&hidden)?;
    let removed = root.join("gone.zip");
    write_zip(&removed, &[("deleted.txt", "x")])?;
    write_zip(&hidden.join("saved.zip"), &[("retained.txt", "x")])?;
    let mut db = initialize(&temp.path().join("index.sqlite"))?;
    let id = add_source(&db, root.to_str().unwrap())?;
    let beat = temp.path().join("beat");
    scan(&mut db, id, None, &beat)?;
    fs::remove_file(removed)?;
    fs::set_permissions(&hidden, fs::Permissions::from_mode(0o0))?;
    let denied = fs::read_dir(&hidden).is_err();
    scan(&mut db, id, None, &beat)?;
    fs::set_permissions(&hidden, fs::Permissions::from_mode(0o700))?;
    assert!(search(&db, "deleted.txt", 0)?.0.is_empty());
    let saved = search(&db, "retained.txt", 0)?.0;
    assert_eq!(saved.len(), 1);
    if denied {
        assert_eq!(saved[0].state, PARTIAL);
        let body = archive_search::report::read(&db, id)?.unwrap();
        assert!(
            body.contains("Нет доступа: 1")
                && body.contains("Ошибок: 0")
                && body.contains("private")
        );
    }
    Ok(())
}

#[test]
fn alias_root_works_for_both_views_even_when_disconnected() -> Result<()> {
    use archive_search::{SearchScope, disk, search_scoped, snapshots::Store};
    use std::os::unix::fs::symlink;
    use std::sync::atomic::AtomicBool;
    let temp = tempdir()?;
    let root = temp.path().join("real");
    fs::create_dir(&root)?;
    let link = temp.path().join("alias");
    symlink("real", &link)?;
    symlink(&root, root.join("loop"))?;
    write_zip(&root.join("one.zip"), &[("file.txt", "a")])?;
    assert_eq!(
        disk::root_key(&link)?.fingerprint(),
        disk::root_key(&root)?.fingerprint()
    );
    let mut db = initialize(&temp.path().join("index.sqlite"))?;
    let id = add_source(&db, link.to_str().unwrap())?;
    scan(&mut db, id, None, &temp.path().join("hb"))?;
    fs::create_dir(temp.path().join("data"))?;
    let file = temp.path().join("data/history.sqlite");
    let mut store = Store::open(&file).unwrap();
    store.add_source(&link, &file).unwrap();
    let source = store.source(&link).unwrap().unwrap();
    store
        .scan(&source, None, &AtomicBool::new(false), |_| {})
        .unwrap();
    fs::rename(&root, temp.path().join("removed"))?;
    scan(&mut db, id, None, &temp.path().join("hb"))?;
    let scope = SearchScope {
        source: Some(id),
        archive: Some(link.join("one.zip")),
        ..Default::default()
    };
    let (hits, _) = search_scoped(&db, "", &scope, 0)?;
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].state, OFFLINE);
    Ok(())
}

#[test]
fn archive_reports_distinguish_errors_from_exclusions_and_are_replaced() -> Result<()> {
    use archive_search::report;
    let temp = tempdir()?;
    let root = temp.path().join("files");
    fs::create_dir_all(root.join("hidden"))?;
    let archive = root.join("hidden/a.zip");
    write_zip(&archive, &[("file.txt", "contents")])?;
    fs::write(root.join("bad.zip"), b"not an archive")?;
    let path = temp.path().join("index.sqlite");
    let mut db = initialize(&path)?;
    let id = add_source(&db, root.to_str().unwrap())?;
    let beat = temp.path().join("beat");
    scan(&mut db, id, None, &beat)?;
    let body = report::read(&db, id)?.unwrap();
    assert!(body.contains("Ошибок: 1") && body.contains("bad.zip"));
    assert!(body.contains("Архивов: 2") && body.contains("Нет доступа: 0"));
    assert_eq!(search(&db, "file.txt", 0)?.0.len(), 1);
    report::set_exclusions(&db, id, "hidden")?;
    assert!(report::set_exclusions(&db, id, "../files").is_err());
    assert!(report::set_exclusions(&db, id, "/outside").is_err());
    fs::remove_file(root.join("bad.zip"))?;
    drop(db);
    let mut db = initialize(&path)?;
    assert_eq!(report::exclusions(&db, id)?, "hidden");
    scan(&mut db, id, None, &beat)?;
    let body = report::read(&db, id)?.unwrap();
    assert!(body.contains("Исключено по правилам: 1") && !body.contains("bad.zip"));
    assert!(body.contains("hidden"));
    assert!(search(&db, "file.txt", 0)?.0.is_empty());
    assert!(archive.is_file());
    db.execute("DELETE FROM sources WHERE id=?", [id])?;
    assert!(report::read(&db, id)?.is_none());
    assert_eq!(report::exclusions(&db, id)?, "");
    Ok(())
}

#[test]
fn stale_disk_selection_does_not_add_any_mounts() -> Result<()> {
    use archive_search::{catalog, disk, sources};
    let temp = tempdir()?;
    let db = initialize(&temp.path().join("index.sqlite"))?;
    let root = disk::disks()?
        .into_iter()
        .find(|d| d.path == Path::new("/"))
        .unwrap();
    let mut changed = root.clone();
    changed.mount_id = u64::MAX;
    assert!(catalog::add_volumes(&db, &[root.clone(), changed]).is_err());
    assert!(sources(&db)?.is_empty());
    let first = catalog::add_volumes(&db, std::slice::from_ref(&root))?;
    assert_eq!(first, catalog::add_volumes(&db, &[root])?);
    assert_eq!(sources(&db)?.len(), 1);
    Ok(())
}

#[test]
fn unified_search_indexes_regular_files_alongside_archives_and_respects_filters() -> Result<()> {
    use archive_search::{HitKind, SearchKind, SearchScope, open_target, search_scoped};
    use std::os::unix::fs::PermissionsExt;

    let temp = tempdir()?;
    let root = temp.path().join("workspace");
    let nested = root.join("nested");
    let blocked = root.join("blocked");
    fs::create_dir_all(&nested)?;
    fs::create_dir_all(&blocked)?;
    fs::write(nested.join("Отчёт.pdf"), b"plain disk report")?;
    fs::write(blocked.join("Секретный отчёт.pdf"), b"restricted")?;
    write_zip(
        &nested.join("bundle.zip"),
        &[("Архив/Отчёт.pdf", "archived report")],
    )?;

    let mut db = initialize(&temp.path().join("index.sqlite3"))?;
    let root_id = add_source(&db, root.to_str().unwrap())?;
    let nested_id = add_source(&db, nested.to_str().unwrap())?;
    let heartbeat = temp.path().join("heartbeat");
    scan(&mut db, root_id, None, &heartbeat)?;
    scan(&mut db, nested_id, None, &heartbeat)?;

    // Overlapping sources deduplicate both disk files and archive entries.
    let all = search(&db, "отчет *.pdf", 0)?.0;
    assert_eq!(all.len(), 3);
    let file_hits = all.iter().filter(|hit| hit.kind == HitKind::File).count();
    let archive_hits = all
        .iter()
        .filter(|hit| hit.kind == HitKind::ArchiveMember)
        .count();
    assert_eq!((file_hits, archive_hits), (2, 1));
    // Exact filename match ranks disk file alongside archive member cleanly.
    assert_eq!(all[0].kind, HitKind::File);
    assert!(all[0].archive.ends_with("nested/Отчёт.pdf"));
    let target = open_target(Path::new(&all[0].archive))?;
    assert_eq!(target, nested.join("Отчёт.pdf"));

    let files_only = search_scoped(
        &db,
        "отчет *.pdf",
        &SearchScope {
            source: Some(nested_id),
            kind: SearchKind::Files,
            ..Default::default()
        },
        0,
    )?
    .0;
    assert_eq!(files_only.len(), 1);
    assert_eq!(files_only[0].kind, HitKind::File);
    assert_eq!(files_only[0].member, "Отчёт.pdf");

    let archives_only = search_scoped(
        &db,
        "отчет *.pdf",
        &SearchScope {
            source: Some(nested_id),
            kind: SearchKind::Archives,
            ..Default::default()
        },
        0,
    )?
    .0;
    assert_eq!(archives_only.len(), 1);
    assert_eq!(archives_only[0].kind, HitKind::ArchiveMember);
    assert_eq!(archives_only[0].member, "Архив/Отчёт.pdf");

    // Archive files themselves are also searchable on disk.
    let zip_file = search_scoped(
        &db,
        "bundle *.zip",
        &SearchScope {
            source: Some(nested_id),
            kind: SearchKind::Files,
            ..Default::default()
        },
        0,
    )?
    .0;
    assert_eq!(zip_file.len(), 1);
    assert_eq!(zip_file[0].kind, HitKind::File);

    // Partial scan preserves regular files in unreadable subtrees while pruning deleted files.
    fs::remove_file(nested.join("Отчёт.pdf"))?;
    fs::set_permissions(&blocked, fs::Permissions::from_mode(0o0))?;
    let denied = fs::read_dir(&blocked).is_err();
    scan(&mut db, root_id, None, &heartbeat)?;
    scan(&mut db, nested_id, None, &heartbeat)?;
    fs::set_permissions(&blocked, fs::Permissions::from_mode(0o700))?;
    let remaining_files = search_scoped(
        &db,
        "отчет *.pdf",
        &SearchScope {
            kind: SearchKind::Files,
            ..Default::default()
        },
        0,
    )?
    .0;
    if denied {
        assert_eq!(remaining_files.len(), 1);
        assert_eq!(remaining_files[0].state, PARTIAL);
        assert!(remaining_files[0].archive.ends_with("Секретный отчёт.pdf"));
    }
    Ok(())
}

#[test]
fn incremental_rescan_keeps_unchanged_prunes_deleted_and_rolls_back_broken_archive() -> Result<()> {
    use archive_search::{SearchKind, SearchScope, search_scoped};

    let temp = tempdir()?;
    let root = temp.path().join("tree");
    fs::create_dir_all(root.join("keep"))?;
    fs::create_dir_all(root.join("drop"))?;
    fs::write(root.join("keep/stable.txt"), b"ok")?;
    fs::write(root.join("drop/vanish.txt"), b"bye")?;
    let archive = root.join("pack.zip");
    write_zip(&archive, &[("inside/original.txt", "v1")])?;
    let gone_archive = root.join("drop/removed.zip");
    write_zip(&gone_archive, &[("old/member.txt", "gone")])?;

    let mut db = initialize(&temp.path().join("index.sqlite3"))?;
    let id = add_source(&db, root.to_str().unwrap())?;
    let heartbeat = temp.path().join("heartbeat");

    // First scan uses the initial-scan fast path (no prior files).
    scan(&mut db, id, None, &heartbeat)?;
    assert_eq!(search(&db, "stable.txt", 0)?.0.len(), 1);
    assert_eq!(search(&db, "vanish.txt", 0)?.0.len(), 1);
    assert_eq!(search(&db, "original.txt", 0)?.0.len(), 1);
    assert_eq!(search(&db, "member.txt", 0)?.0.len(), 1);

    // Rescan exercises IdBitSet tracking, pruning, and streaming rollback on corrupt archive.
    fs::remove_file(root.join("drop/vanish.txt"))?;
    fs::remove_file(&gone_archive)?;
    fs::write(root.join("keep/added.txt"), b"new")?;
    fs::write(&archive, b"corrupted zip bytes")?;
    scan(&mut db, id, None, &heartbeat)?;

    let files = search_scoped(
        &db,
        "*.txt",
        &SearchScope {
            source: Some(id),
            kind: SearchKind::Files,
            ..Default::default()
        },
        0,
    )?
    .0;
    let names: Vec<_> = files.iter().map(|h| h.member.as_str()).collect();
    assert!(names.contains(&"keep/stable.txt"));
    assert!(names.contains(&"keep/added.txt"));
    assert!(!names.contains(&"drop/vanish.txt"));

    // Removed archive is pruned, while corrupted archive keeps prior entries as PARTIAL.
    assert!(search(&db, "member.txt", 0)?.0.is_empty());
    let preserved = search(&db, "original.txt", 0)?.0;
    assert_eq!(preserved.len(), 1);
    assert_eq!(preserved[0].state, PARTIAL);
    Ok(())
}

#[test]
fn legacy_paths_keep_their_identity_across_search_and_rescan() -> Result<()> {
    use archive_search::{open_target, report, sources};
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let temp = tempdir()?;
    let root = temp.path().join("Документы");
    fs::create_dir(&root)?;
    let normal = root.join("отчёт.txt");
    let legacy = root.join(OsStr::from_bytes(b"\xee\xf2\xf7\xb8\xf2.txt"));
    let nested = root
        .join(OsStr::from_bytes(b"\xef\xeb\xe0\xed"))
        .join("смета.txt");
    let unknown = root.join(OsStr::from_bytes(b"\x98.bin"));
    fs::write(&normal, b"UTF-8")?;
    let index = temp.path().join("index.sqlite3");
    let heartbeat = temp.path().join("heartbeat");
    let mut db = initialize(&index)?;
    let id = add_source(&db, root.to_str().unwrap())?;
    scan(&mut db, id, None, &heartbeat)?;

    fs::write(&legacy, b"Windows-1251")?;
    fs::create_dir(nested.parent().unwrap())?;
    fs::write(&nested, b"nested")?;
    fs::write(&unknown, b"raw")?;
    scan(&mut db, id, None, &heartbeat)?;
    drop(db);
    let mut db = initialize(&index)?;
    scan(&mut db, id, None, &heartbeat)?;
    let hits = search(&db, "отчет *.txt", 0)?.0;
    assert_eq!(hits.len(), 2);
    for (path, expected) in [(&normal, "UTF-8"), (&legacy, "Windows-1251")] {
        let hit = hits.iter().find(|h| h.archive == *path).unwrap();
        assert_eq!(hit.member, "отчёт.txt");
        assert_eq!(fs::read_to_string(open_target(&hit.archive)?)?, expected);
    }
    assert_eq!(search(&db, "план смета", 0)?.0[0].archive, nested);
    let escaped = archive_search::display_path(unknown.file_name().unwrap().as_ref());
    assert_eq!(escaped, "%98.bin");
    assert_eq!(search(&db, &escaped, 0)?.0[0].archive, unknown);
    let report = report::read(&db, id)?.unwrap();
    assert!(report.contains("Файлов: 4"));
    assert!(report.contains("Ошибок: 0"));
    assert!(report.contains("не в UTF-8: 3"));
    assert!(report.contains("Документы/план/смета.txt"));
    assert_eq!(sources(&db)?[0].state, ONLINE);

    fs::remove_file(legacy)?;
    fs::remove_file(nested)?;
    fs::remove_file(unknown)?;
    scan(&mut db, id, None, &heartbeat)?;
    let hits = search(&db, "отчет", 0)?.0;
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].archive, normal);
    assert!(!report::read(&db, id)?.unwrap().contains("не в UTF-8"));
    Ok(())
}

#[test]
fn legacy_zip_can_be_browsed_and_extracted_independently() -> Result<()> {
    use archive_search::{SearchKind, SearchScope, report, search_scoped, sources};
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let temp = tempdir()?;
    let root = temp.path().join("Архивы");
    fs::create_dir(&root)?;
    let normal = root.join("отчёт.ZIP");
    let legacy = root.join(OsStr::from_bytes(b"\xee\xf2\xf7\xb8\xf2.ZIP"));
    write_zip(&normal, &[("inner.txt", "UTF-8")])?;
    write_zip(&legacy, &[("inner.txt", "Windows-1251")])?;
    let mut db = initialize(&temp.path().join("index.sqlite3"))?;
    let id = add_source(&db, root.to_str().unwrap())?;
    let heartbeat = temp.path().join("heartbeat");
    scan(&mut db, id, None, &heartbeat)?;
    scan(&mut db, id, None, &heartbeat)?;
    let mut scope = SearchScope {
        source: Some(id),
        kind: SearchKind::Archives,
        archive: None,
    };
    assert_eq!(search_scoped(&db, "отчет *.txt", &scope, 0)?.0.len(), 2);
    scope.archive = Some(legacy.clone());
    let hits = search_scoped(&db, "", &scope, 0)?.0;
    assert_eq!(hits.len(), 1);
    let hit = &hits[0];
    assert_eq!(hit.archive, legacy);
    let output = temp.path().join("extracted.txt");
    extract(
        &hit.archive,
        hit.ordinal,
        &hit.member,
        &hit.stamp,
        None,
        &output,
    )?;
    assert_eq!(fs::read_to_string(output)?, "Windows-1251");

    fs::write(&legacy, b"broken zip")?;
    scan(&mut db, id, None, &heartbeat)?;
    assert_eq!(sources(&db)?[0].state, PARTIAL);
    assert!(report::read(&db, id)?.unwrap().contains("Ошибок: 1"));
    fs::remove_file(legacy)?;
    scan(&mut db, id, None, &heartbeat)?;
    assert!(search_scoped(&db, "", &scope, 0)?.0.is_empty());
    assert_eq!(search(&db, "inner", 0)?.0[0].archive, normal);
    Ok(())
}
