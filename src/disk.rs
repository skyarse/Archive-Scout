use crate::report::{Rules, Stats};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::{CString, OsStr, OsString};
use std::fs::{self, File};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

pub const HOST_ROOT: &str = "/run/host/root";

#[derive(Clone, Debug)]
pub struct Disk {
    pub path: PathBuf,
    pub device: String,
    pub kind: String,
    pub inside: PathBuf,
    pub space: Option<Space>,
    pub mount_id: u64,
}

#[derive(Debug, Default)]
pub struct Drive {
    pub name: String,
    pub volumes: Vec<Disk>,
    pub inactive: Vec<String>,
}

impl Disk {
    pub fn description(&self) -> String {
        let volume = if self.kind == "btrfs" {
            format!("Btrfs · подтом {}", self.inside.display())
        } else {
            self.kind.clone()
        };
        let place = match self.path.to_str() {
            Some("/") => "Система (/)".into(),
            Some("/home") => "Домашние папки (/home)".into(),
            _ => self.path.display().to_string(),
        };
        format!("{place} · {} · {volume}", self.device)
    }

    pub fn still_mounted(&self) -> bool {
        Root::open(&self.path).is_ok_and(|root| root.stat.stx_mnt_id == self.mount_id)
    }
}

#[derive(Debug)]
struct Mount {
    id: u64,
    parent: u64,
    inside: PathBuf,
    point: PathBuf,
    device: String,
    kind: String,
}

pub fn host_path(path: &Path) -> PathBuf {
    if Path::new("/.flatpak-info").exists() {
        Path::new(HOST_ROOT).join(path.strip_prefix("/").unwrap_or(path))
    } else {
        path.to_path_buf()
    }
}

pub fn selected_path(path: &Path) -> PathBuf {
    if Path::new("/.flatpak-info").exists() {
        if let Ok(relative) = path.strip_prefix(HOST_ROOT) {
            return Path::new("/").join(relative);
        }
    }
    path.to_path_buf()
}

pub fn normalize(path: &Path) -> io::Result<PathBuf> {
    if !path.is_absolute() || path.components().any(|part| part == Component::ParentDir) {
        return Err(io::Error::other("Требуется абсолютный путь без «..»."));
    }
    Ok(path.components().collect())
}

fn unescape(input: &[u8]) -> OsString {
    let mut output = Vec::with_capacity(input.len());
    let mut index = 0;
    while index < input.len() {
        if input[index] == b'\\' && input.len() >= index + 4 {
            let octal = &input[index + 1..index + 4];
            if let [a @ b'0'..=b'3', b @ b'0'..=b'7', c @ b'0'..=b'7'] = octal {
                output.push((a - b'0') * 64 + (b - b'0') * 8 + (c - b'0'));
                index += 4;
                continue;
            }
        }
        output.push(input[index]);
        index += 1;
    }
    OsString::from_vec(output)
}

fn mounts() -> io::Result<Vec<Mount>> {
    let content = fs::read("/proc/self/mountinfo")?;
    Ok(content
        .split(|byte| *byte == b'\n')
        .filter_map(|line| {
            let mut fields = line.split(|byte| *byte == b' ');
            let id = std::str::from_utf8(fields.next()?).ok()?.parse().ok()?;
            let parent = std::str::from_utf8(fields.next()?).ok()?.parse().ok()?;
            let inside = PathBuf::from(unescape(fields.nth(1)?));
            let point = PathBuf::from(unescape(fields.next()?));
            fields.find(|field| *field == b"-")?;
            let kind = String::from_utf8_lossy(fields.next()?).into_owned();
            let device = unescape(fields.next()?).to_string_lossy().into_owned();
            Some(Mount {
                id,
                parent,
                inside,
                point,
                device,
                kind,
            })
        })
        .collect())
}

pub fn disks() -> io::Result<Vec<Disk>> {
    let base = host_path(Path::new("/"));
    let mut disks = Vec::new();
    for mount in mounts()? {
        if !mount.point.starts_with(&base) {
            continue;
        }
        if mount.point != base
            && ((!mount.device.starts_with("/dev/") && mount.kind != "fuseblk")
                || mount.device.starts_with("/dev/loop"))
        {
            continue;
        }
        let path = selected_path(&mount.point);
        if let Ok(root) = Root::open(&path) {
            if root.stat.stx_mnt_id == mount.id
                && !disks.iter().any(|disk: &Disk| disk.path == path)
            {
                disks.push(Disk {
                    path,
                    device: mount.device,
                    kind: mount.kind,
                    inside: mount.inside,
                    mount_id: mount.id,
                    space: root.space().ok(),
                });
            }
        }
    }
    disks.sort_by(|left, right| left.path.cmp(&right.path));
    Ok(disks)
}

// Follow device-mapper only when it has a single backing device. A RAID or
// multi-disk volume must not be attributed to an arbitrary physical drive.
fn backing(sys: &Path, name: &str) -> String {
    let mut current = name.to_owned();
    for _ in 0..16 {
        let Ok(entries) = fs::read_dir(sys.join(&current).join("slaves")) else {
            break;
        };
        let slaves: Vec<_> = entries.flatten().map(|e| e.file_name()).collect();
        if slaves.len() != 1 {
            break;
        }
        current = slaves[0].to_string_lossy().into_owned();
    }
    current
}

fn physical(sys: &Path, name: &str) -> String {
    let path = sys.join(name);
    if path.join("partition").exists() {
        if let Ok(real) = fs::canonicalize(&path) {
            if let Some(parent) = real.parent().and_then(Path::file_name) {
                return parent.to_string_lossy().into_owned();
            }
        }
    }
    name.to_owned()
}

pub fn drives() -> io::Result<Vec<Drive>> {
    Ok(group_drives(disks()?, Path::new("/sys/class/block")))
}

fn group_drives(disks: Vec<Disk>, sys: &Path) -> Vec<Drive> {
    let mut aliases = HashMap::new();
    let mut partitions = Vec::new();
    for entry in fs::read_dir(sys).into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if let Ok(map) = fs::read_to_string(entry.path().join("dm/name")) {
            aliases.insert(format!("/dev/mapper/{}", map.trim()), name.clone());
        }
        if entry.path().join("partition").exists()
            || (entry.path().join("device").exists() && !name.starts_with("sr"))
        {
            partitions.push(name);
        }
    }
    let mut groups = BTreeMap::<String, Drive>::new();
    let mut active = HashSet::new();
    for volume in disks {
        let node = aliases
            .get(&volume.device)
            .map(String::as_str)
            .unwrap_or_else(|| {
                volume
                    .device
                    .strip_prefix("/dev/")
                    .unwrap_or(&volume.device)
            });
        if node.contains('/') || matches!(node, "." | "..") {
            groups
                .entry("Другие тома".into())
                .or_default()
                .volumes
                .push(volume);
            continue;
        }
        let leaf = backing(sys, node);
        let parent = physical(sys, &leaf);
        active.insert(leaf);
        let group = groups.entry(parent).or_default();
        if !group
            .volumes
            .iter()
            .any(|other| other.device == volume.device && other.inside == volume.inside)
        {
            group.volumes.push(volume);
        }
    }
    for name in &partitions {
        if active.contains(name) {
            continue;
        }
        let parent = physical(sys, name);
        if &parent == name
            && partitions
                .iter()
                .any(|n| n != name && physical(sys, n) == parent)
        {
            continue;
        }
        groups
            .entry(parent)
            .or_default()
            .inactive
            .push(format!("/dev/{name}"));
    }
    let mut drives = Vec::new();
    for (name, mut group) in groups {
        let model = fs::read_to_string(sys.join(&name).join("device/model")).unwrap_or_default();
        group.name = if model.trim().is_empty() {
            name
        } else {
            format!("{} · {name}", model.trim())
        };
        group.inactive.sort();
        drives.push(group);
    }
    drives.sort_by_key(|drive| drive.volumes.is_empty());
    drives
}

fn hex_path(path: &Path) -> String {
    use std::fmt::Write;
    let bytes = path.as_os_str().as_bytes();
    let mut text = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(text, "{byte:02x}");
    }
    text
}

fn mount_scope(base: &Path, mount_id: u64) -> io::Result<String> {
    let mut boundaries: Vec<_> = mounts()?
        .into_iter()
        .filter(|mount| mount.parent == mount_id && mount.point != base)
        .filter_map(|mount| mount.point.strip_prefix(base).ok().map(hex_path))
        .collect();
    boundaries.sort_unstable();
    boundaries.dedup();
    Ok(boundaries.join(","))
}

fn with_cstr<T>(
    name: &OsStr,
    f: impl FnOnce(*const libc::c_char) -> io::Result<T>,
) -> io::Result<T> {
    let bytes = name.as_bytes();
    if bytes.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Имя файла содержит нулевой байт.",
        ));
    }
    if bytes.len() < 512 {
        let mut stack = [0u8; 512];
        stack[..bytes.len()].copy_from_slice(bytes);
        f(stack.as_ptr().cast())
    } else {
        let heap = CString::new(bytes)?;
        f(heap.as_ptr())
    }
}

fn open_at(dir: &File, name: &OsStr, flags: libc::c_int) -> io::Result<File> {
    with_cstr(name, |ptr| {
        let fd = unsafe { libc::openat(dir.as_raw_fd(), ptr, flags | libc::O_CLOEXEC) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(unsafe { File::from_raw_fd(fd) })
    })
}

fn stat(dir: &File, name: &OsStr) -> io::Result<libc::statx> {
    with_cstr(name, |ptr| {
        let mut value = std::mem::MaybeUninit::zeroed();
        let flags = libc::AT_EMPTY_PATH | libc::AT_SYMLINK_NOFOLLOW | libc::AT_NO_AUTOMOUNT;
        let bits = libc::STATX_TYPE
            | libc::STATX_INO
            | libc::STATX_NLINK
            | libc::STATX_BLOCKS
            | libc::STATX_MNT_ID;
        let result = unsafe { libc::statx(dir.as_raw_fd(), ptr, flags, bits, value.as_mut_ptr()) };
        if result != 0 {
            return Err(io::Error::last_os_error());
        }
        let value = unsafe { value.assume_init() };
        if value.stx_mask & libc::STATX_MNT_ID == 0 {
            return Err(io::Error::other(
                "Ядро не вернуло идентификатор точки монтирования.",
            ));
        }
        Ok(value)
    })
}

fn directory_flags() -> libc::c_int {
    libc::O_DIRECTORY | libc::O_NOFOLLOW
}

struct Root {
    mapped: PathBuf,
    file: File,
    stat: libc::statx,
}

impl Root {
    fn open(path: &Path) -> io::Result<Self> {
        let path = normalize(path)?;
        // Resolve only the user-selected root. Child links remain excluded.
        let (_, mapped) =
            crate::resolve(&path, crate::filesystem_root().as_deref()).map_err(io::Error::other)?;
        let mut file = File::options()
            .read(true)
            .custom_flags(libc::O_PATH | directory_flags())
            .open("/")?;
        for part in mapped.components() {
            if let Component::Normal(name) = part {
                file = open_at(&file, name, libc::O_PATH | directory_flags())?;
            }
        }
        let stat = stat(&file, OsStr::new(""))?;
        Ok(Self { mapped, file, stat })
    }

    fn key(&self) -> io::Result<RootKey> {
        let mut info = std::mem::MaybeUninit::<libc::statfs>::zeroed();
        if unsafe { libc::fstatfs(self.file.as_raw_fd(), info.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let info = unsafe { info.assume_init() };
        let fsid = unsafe { std::mem::transmute::<libc::fsid_t, [i32; 2]>(info.f_fsid) };
        let fs = format!("{:x}:{:x}:{:x}", info.f_type, fsid[0], fsid[1]);
        let mount = mounts()?
            .into_iter()
            .find(|mount| mount.id == self.stat.stx_mnt_id)
            .ok_or_else(|| io::Error::other("Точка монтирования недоступна."))?;
        let offset = self
            .mapped
            .strip_prefix(&mount.point)
            .map_err(io::Error::other)?;
        let inside = if offset.as_os_str().is_empty() {
            mount.inside
        } else {
            mount.inside.join(offset)
        };
        Ok(RootKey {
            fs,
            inside,
            inode: self.stat.stx_ino,
            mount_id: self.stat.stx_mnt_id,
            device: (self.stat.stx_dev_major, self.stat.stx_dev_minor),
        })
    }

    fn space(&self) -> io::Result<Space> {
        let mut info = std::mem::MaybeUninit::<libc::statvfs>::zeroed();
        if unsafe { libc::fstatvfs(self.file.as_raw_fd(), info.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let info = unsafe { info.assume_init() };
        Ok(Space {
            available: info.f_bavail.saturating_mul(info.f_frsize),
            total: info.f_blocks.saturating_mul(info.f_frsize),
        })
    }
}

#[derive(Clone, Debug)]
pub struct RootKey {
    pub fs: String,
    pub inside: PathBuf,
    pub inode: u64,
    mount_id: u64,
    device: (u32, u32),
}

impl RootKey {
    pub fn fingerprint(&self) -> String {
        format!("{}:{}:{}", self.fs, self.inode, hex_path(&self.inside))
    }
}

pub fn root_key(path: &Path) -> io::Result<RootKey> {
    Root::open(path)?.key()
}

#[derive(Debug, Clone)]
pub struct Space {
    pub available: u64,
    pub total: u64,
}

pub fn space(path: &Path, expected: &str) -> io::Result<Space> {
    let root = Root::open(path)?;
    if root.key()?.fingerprint() != expected {
        return Err(unavailable(path));
    }
    root.space()
}

#[derive(Debug, Default, Clone)]
pub struct Progress {
    pub items: u64,
    pub bytes: u64,
}

#[derive(Debug, Default)]
pub struct Report {
    pub stats: Stats,
    pub skipped: u64,
    pub first_error: Option<String>,
    pub bytes: u64,
    pub scope: String,
}

impl Report {
    fn skip(&mut self, path: &Path, error: io::Error) {
        self.skipped += 1;
        let error = anyhow::Error::from(error);
        self.stats.problem(path, &error);
        if self.first_error.is_none() {
            self.first_error = Some(format!("{} — {error}", path.display()));
        }
    }
}

pub struct Entry<'a> {
    pub path: &'a Path,
    pub directory: bool,
    pub bytes: u64,
    pub certain: bool,
    pub linked: bool,
}

pub enum Event<'a> {
    Entry(Entry<'a>),
    Gap(&'a Path),
}

pub fn check_cancel(cancelled: &AtomicBool) -> io::Result<()> {
    if cancelled.load(Ordering::Relaxed) {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "Сканирование отменено.",
        ));
    }
    Ok(())
}

fn unavailable(path: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::NotConnected,
        format!("Источник недоступен или изменился: {}", path.display()),
    )
}

pub fn walk(
    rules: &Rules,
    path: &Path,
    expected: &str,
    excluded: Option<(u32, u32, u64)>,
    cancelled: &AtomicBool,
    mut progress: impl FnMut(&Progress),
    mut record: impl FnMut(Event<'_>) -> io::Result<()>,
) -> io::Result<Report> {
    check_cancel(cancelled)?;
    let root = Root::open(path).map_err(|_| unavailable(path))?;
    let before = root.key()?;
    if before.fingerprint() != expected {
        return Err(unavailable(path));
    }
    let started = Instant::now();
    let scope = mount_scope(&root.mapped, before.mount_id)?;
    let mut context = Walk {
        rules,
        base: path,
        mount_id: before.mount_id,
        device: before.device,
        excluded,
        cancelled,
        progress: &mut progress,
        record: &mut record,
        current: Progress::default(),
        report: Report::default(),
        hard_links: HashSet::new(),
        link_entries: 0,
        path: PathBuf::new(),
    };
    let bytes = context.directory(&root.file, &root.stat)?;
    let reopened = Root::open(path).map_err(|_| unavailable(path))?;
    let after = reopened.key()?;
    if before.mount_id != after.mount_id || before.fingerprint() != after.fingerprint() {
        return Err(unavailable(path));
    }
    if mount_scope(&reopened.mapped, after.mount_id)? != scope {
        return Err(io::Error::other(
            "Во время обхода изменились точки монтирования.",
        ));
    }
    check_cancel(cancelled)?;
    (context.progress)(&context.current);
    context.report.bytes = bytes;
    context.report.scope = scope + &rules.scope();
    context.report.stats.elapsed = started.elapsed();
    Ok(context.report)
}

type Recorder<'a> = dyn FnMut(Event<'_>) -> io::Result<()> + 'a;

struct Walk<'a> {
    base: &'a Path,
    rules: &'a Rules,
    mount_id: u64,
    device: (u32, u32),
    excluded: Option<(u32, u32, u64)>,
    cancelled: &'a AtomicBool,
    progress: &'a mut dyn FnMut(&Progress),
    record: &'a mut Recorder<'a>,
    current: Progress,
    report: Report,
    hard_links: HashSet<u64>,
    link_entries: u64,
    path: PathBuf,
}

pub fn directory_identity(path: &Path) -> io::Result<(u32, u32, u64)> {
    let file = File::open(path)?;
    let info = stat(&file, OsStr::new(""))?;
    Ok((info.stx_dev_major, info.stx_dev_minor, info.stx_ino))
}

impl Walk<'_> {
    fn skip_current(&mut self, error: io::Error) -> io::Result<()> {
        let full = self.base.join(&self.path);
        self.report.skip(&full, error);
        (self.record)(Event::Gap(&self.path))
    }

    fn count(&mut self, bytes: u64) {
        self.current.items += 1;
        self.current.bytes = self.current.bytes.saturating_add(bytes);
        if self.current.items % 128 == 0 {
            (self.progress)(&self.current);
        }
    }

    fn visit_entry(&mut self, dir: &File, name: &OsStr, bytes: &mut u64) -> io::Result<()> {
        if self.rules.matches(&self.path) {
            self.report.stats.exclude(&self.base.join(&self.path));
            return Ok(());
        }
        let info = match stat(dir, name) {
            Ok(info) => info,
            Err(error) => {
                self.skip_current(error)?;
                return Ok(());
            }
        };
        if info.stx_mnt_id != self.mount_id
            || (info.stx_dev_major, info.stx_dev_minor) != self.device
        {
            self.report.stats.mount(&self.base.join(&self.path));
            return Ok(());
        }
        let identity = (info.stx_dev_major, info.stx_dev_minor, info.stx_ino);
        match info.stx_mode & libc::S_IFMT as u16 {
            mode if mode == libc::S_IFDIR as u16 => {
                if self.excluded == Some(identity) {
                    return Ok(());
                }
                let opened =
                    open_at(dir, name, libc::O_PATH | directory_flags()).and_then(|file| {
                        let opened_info = stat(&file, OsStr::new(""))?;
                        if opened_info.stx_mnt_id != self.mount_id
                            || opened_info.stx_ino != info.stx_ino
                        {
                            return Err(io::Error::other("Папка изменилась во время обхода."));
                        }
                        Ok(file)
                    });
                match opened {
                    Ok(file) => {
                        *bytes = bytes.saturating_add(self.directory(&file, &info)?);
                    }
                    Err(error) => self.skip_current(error)?,
                }
            }
            mode if mode == libc::S_IFREG as u16 => {
                self.report.stats.files += 1;
                if crate::is_archive(&self.path) {
                    self.report.stats.archives += 1;
                }
                let linked = info.stx_nlink > 1;
                self.link_entries += u64::from(linked);
                let allocated = if !linked || self.hard_links.insert(info.stx_ino) {
                    info.stx_blocks.saturating_mul(512)
                } else {
                    0
                };
                self.count(allocated);
                *bytes = bytes.saturating_add(allocated);
                (self.record)(Event::Entry(Entry {
                    path: &self.path,
                    directory: false,
                    bytes: allocated,
                    certain: true,
                    linked,
                }))?;
            }
            _ => {}
        }
        Ok(())
    }

    fn directory(&mut self, dir: &File, info: &libc::statx) -> io::Result<u64> {
        check_cancel(self.cancelled)?;
        let skipped_before = self.report.skipped;
        let links_before = self.link_entries;
        let mut bytes = info.stx_blocks.saturating_mul(512);
        self.count(bytes);
        self.report.stats.directories += 1;
        let entries = fs::read_dir(format!("/proc/self/fd/{}", dir.as_raw_fd()));
        let mut names = Vec::new();
        match entries {
            Ok(entries) => {
                for entry in entries {
                    check_cancel(self.cancelled)?;
                    match entry {
                        Ok(entry) => names.push(entry.file_name()),
                        Err(error) => self.skip_current(error)?,
                    }
                }
            }
            Err(error) if self.path.as_os_str().is_empty() => return Err(error),
            Err(error) => self.skip_current(error)?,
        }
        names.sort_unstable();
        for name in names {
            check_cancel(self.cancelled)?;
            self.path.push(&name);
            let result = self.visit_entry(dir, &name, &mut bytes);
            self.path.pop();
            result?;
        }
        if !self.path.as_os_str().is_empty() {
            (self.record)(Event::Entry(Entry {
                path: &self.path,
                directory: true,
                bytes,
                certain: self.report.skipped == skipped_before,
                linked: self.link_entries != links_before,
            }))?;
        }
        Ok(bytes)
    }
}

pub fn reveal(path: &Path, relative: &Path, expected: &str) -> io::Result<PathBuf> {
    let root = Root::open(path)?;
    if root.key()?.fingerprint() != expected {
        return Err(unavailable(path));
    }
    let mut dir = root.file;
    let mut visible = path.to_path_buf();
    let mut parts = relative.components().peekable();
    while let Some(Component::Normal(name)) = parts.next() {
        let Ok(info) = stat(&dir, name) else {
            break;
        };
        if info.stx_mnt_id != root.stat.stx_mnt_id
            || info.stx_mode & libc::S_IFMT as u16 == libc::S_IFLNK as u16
        {
            break;
        }
        if parts.peek().is_some() {
            let Ok(next) = open_at(&dir, name, libc::O_PATH | directory_flags()) else {
                break;
            };
            dir = next;
        }
        visible.push(name);
    }
    Ok(visible)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn groups_partitions_and_btrfs_subvolumes_without_duplicate_bind_mounts() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let sys = temp.path().join("block");
        let device = temp.path().join("devices/nvme0n1");
        fs::create_dir_all(&sys)?;
        fs::create_dir_all(device.join("device"))?;
        symlink(&device, sys.join("nvme0n1"))?;
        for n in ["nvme0n1p1", "nvme0n1p2", "nvme0n1p3"] {
            fs::create_dir(device.join(n))?;
            fs::write(device.join(n).join("partition"), b"1")?;
            symlink(device.join(n), sys.join(n))?;
        }
        fs::create_dir_all(sys.join("dm-0/slaves"))?;
        fs::create_dir(sys.join("dm-0/dm"))?;
        fs::write(sys.join("dm-0/dm/name"), b"fedora\n")?;
        symlink(sys.join("nvme0n1p3"), sys.join("dm-0/slaves/nvme0n1p3"))?;
        let volume = |path: &str, inside: &str, dev: &str| Disk {
            path: path.into(),
            device: dev.to_owned(),
            kind: "btrfs".into(),
            inside: inside.into(),
            mount_id: 1,
            space: None,
        };
        let volumes = vec![
            volume("/", "/root", "/dev/mapper/fedora"),
            volume("/home", "/home", "/dev/mapper/fedora"),
            volume("/duplicate", "/home", "/dev/mapper/fedora"),
            volume("/boot", "/", "/dev/nvme0n1p1"),
            volume("/usb", "/", "/dev/sdb1"),
        ];
        let groups = group_drives(volumes, &sys);
        assert_eq!(groups.len(), 2);
        let system = groups.iter().find(|g| g.name == "nvme0n1").unwrap();
        assert_eq!(system.volumes.len(), 3);
        assert_eq!(system.inactive, ["/dev/nvme0n1p2"]);
        assert!(system.volumes[1].description().contains("подтом /home"));
        Ok(())
    }
}
