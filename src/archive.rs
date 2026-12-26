use crate::query::fold;
use crate::{Heartbeat, fingerprint};
use anyhow::{Context, Result, bail, ensure};
use std::ffi::{CStr, c_char, c_int, c_void};
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::ptr;
use std::sync::Once;
use zip::ZipArchive;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArchiveFormat {
    Zip,
    SevenZ,
    Rar,
    Tar,
    TarGz,
    TarBz2,
    TarXz,
    TarZst,
}

impl ArchiveFormat {
    pub fn label(self) -> &'static str {
        match self {
            Self::Zip => "ZIP",
            Self::SevenZ => "7z",
            Self::Rar => "RAR",
            Self::Tar | Self::TarGz | Self::TarBz2 | Self::TarXz | Self::TarZst => "TAR",
        }
    }
}

pub fn detect_archive(path: &Path) -> Option<ArchiveFormat> {
    let name = path.file_name()?.as_encoded_bytes();
    let has = |suffix: &str| {
        name.len() > suffix.len()
            && name[name.len() - suffix.len()..].eq_ignore_ascii_case(suffix.as_bytes())
    };
    if has(".tar.gz") || has(".tgz") {
        Some(ArchiveFormat::TarGz)
    } else if has(".tar.bz2") || has(".tbz2") || has(".tbz") {
        Some(ArchiveFormat::TarBz2)
    } else if has(".tar.xz") || has(".txz") {
        Some(ArchiveFormat::TarXz)
    } else if has(".tar.zst") || has(".tar.zstd") || has(".tzst") {
        Some(ArchiveFormat::TarZst)
    } else if has(".tar") {
        Some(ArchiveFormat::Tar)
    } else if has(".zip") {
        Some(ArchiveFormat::Zip)
    } else if has(".7z") {
        Some(ArchiveFormat::SevenZ)
    } else if has(".rar") {
        Some(ArchiveFormat::Rar)
    } else {
        None
    }
}

pub fn is_archive(path: &Path) -> bool {
    detect_archive(path).is_some()
}

fn normalize_member(raw: &str) -> String {
    let mut normalized = raw.replace('\\', "/");
    while let Some(rest) = normalized.strip_prefix("./") {
        normalized = rest.to_owned();
    }
    normalized
}

// A large archive can spend the entire watchdog interval reading its directory or stream.
pub(crate) struct ArchiveReader<'a> {
    pub(crate) file: &'a File,
    pub(crate) heartbeat: &'a Heartbeat,
}

impl Read for ArchiveReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.file.read(buf)?;
        self.heartbeat.pulse()?;
        Ok(n)
    }
}

impl Seek for ArchiveReader<'_> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.file.seek(pos)
    }
}

pub(crate) fn stream_entries(
    path: &Path,
    format: ArchiveFormat,
    heartbeat: &Heartbeat,
    on_entry: impl FnMut(usize, &str, &str) -> Result<()>,
) -> Result<String> {
    match format {
        ArchiveFormat::Zip => stream_zip_entries(path, heartbeat, on_entry),
        other => stream_libarchive_entries(path, other, heartbeat, on_entry),
    }
}

pub(crate) fn extract_member(
    archive: &Path,
    format: ArchiveFormat,
    ordinal: usize,
    member: &str,
    stamp: &str,
    destination: &Path,
) -> Result<()> {
    match format {
        ArchiveFormat::Zip => extract_zip(archive, ordinal, member, stamp, destination),
        other => extract_libarchive(archive, other, ordinal, member, stamp, destination),
    }
}

fn stream_zip_entries(
    path: &Path,
    heartbeat: &Heartbeat,
    mut on_entry: impl FnMut(usize, &str, &str) -> Result<()>,
) -> Result<String> {
    let file = File::open(path)?;
    let before = fingerprint(&file.metadata()?);
    let archive = ZipArchive::new(ArchiveReader {
        file: &file,
        heartbeat,
    })?;
    let mut normalized = String::new();
    for (ordinal, name) in archive.file_names().enumerate() {
        let name = name?;
        heartbeat.pulse()?;
        if !name.ends_with(['/', '\\']) {
            let clean = if name.contains('\\') {
                normalized.clear();
                normalized.push_str(&name.replace('\\', "/"));
                normalized.as_str()
            } else {
                &name
            };
            let folded = fold(clean);
            on_entry(ordinal, clean, &folded)?;
        }
    }
    ensure!(
        before == fingerprint(&file.metadata()?) && before == fingerprint(&fs::metadata(path)?),
        "Архив изменился во время чтения"
    );
    Ok(before)
}

fn extract_zip(
    archive: &Path,
    ordinal: usize,
    member: &str,
    stamp: &str,
    destination: &Path,
) -> Result<()> {
    let file = File::open(archive)?;
    ensure!(
        fingerprint(&file.metadata()?) == stamp,
        "Архив изменился. Обновите индекс"
    );
    let mut zip = ZipArchive::new(&file)?;
    let entry = match zip.by_index(ordinal) {
        Ok(entry) => entry,
        Err(zip::result::ZipError::UnsupportedArchive(message)) => {
            bail!("Файл защищён паролем или использует неподдерживаемое сжатие: {message}")
        }
        Err(error) => return Err(error.into()),
    };
    ensure!(
        entry.name()?.replace('\\', "/") == member && !entry.is_dir() && !entry.is_symlink(),
        "Выбранный элемент не является обычным файлом"
    );
    let size = entry.size();
    let mut output =
        tempfile::NamedTempFile::new_in(destination.parent().context("Нет папки назначения")?)?;
    let copied = io::copy(&mut entry.take(size.saturating_add(1)), &mut output)?;
    ensure!(copied == size, "Размер извлечённого файла не совпадает");
    ensure!(
        fingerprint(&file.metadata()?) == stamp && fingerprint(&fs::metadata(archive)?) == stamp,
        "Архив изменился во время извлечения"
    );
    output.flush()?;
    output.persist_noclobber(destination)?;
    Ok(())
}

// --- libarchive FFI for TAR (.tar/.tar.gz/.tar.bz2/.tar.xz/.tar.zst), 7z, and RAR ---

#[repr(C)]
struct RawArchive {
    _private: [u8; 0],
}

#[repr(C)]
struct RawEntry {
    _private: [u8; 0],
}

const ARCHIVE_EOF: c_int = 1;
const ARCHIVE_OK: c_int = 0;
const ARCHIVE_WARN: c_int = -20;

const AE_IFMT: libc::mode_t = 0o170000;
const AE_IFREG: libc::mode_t = 0o100000;

type ReadCb = unsafe extern "C" fn(*mut RawArchive, *mut c_void, *mut *const c_void) -> isize;
type SkipCb = unsafe extern "C" fn(*mut RawArchive, *mut c_void, i64) -> i64;
type SeekCb = unsafe extern "C" fn(*mut RawArchive, *mut c_void, i64, c_int) -> i64;

#[link(name = "archive")]
unsafe extern "C" {
    fn archive_read_new() -> *mut RawArchive;
    fn archive_read_free(a: *mut RawArchive) -> c_int;
    fn archive_read_support_format_tar(a: *mut RawArchive) -> c_int;
    fn archive_read_support_format_7zip(a: *mut RawArchive) -> c_int;
    fn archive_read_support_format_rar(a: *mut RawArchive) -> c_int;
    fn archive_read_support_format_rar5(a: *mut RawArchive) -> c_int;
    fn archive_read_support_filter_gzip(a: *mut RawArchive) -> c_int;
    fn archive_read_support_filter_bzip2(a: *mut RawArchive) -> c_int;
    fn archive_read_support_filter_xz(a: *mut RawArchive) -> c_int;
    fn archive_read_support_filter_zstd(a: *mut RawArchive) -> c_int;
    fn archive_read_set_options(a: *mut RawArchive, opts: *const c_char) -> c_int;
    fn archive_read_set_read_callback(a: *mut RawArchive, cb: ReadCb) -> c_int;
    fn archive_read_set_skip_callback(a: *mut RawArchive, cb: SkipCb) -> c_int;
    fn archive_read_set_seek_callback(a: *mut RawArchive, cb: SeekCb) -> c_int;
    fn archive_read_set_callback_data(a: *mut RawArchive, data: *mut c_void) -> c_int;
    fn archive_read_open1(a: *mut RawArchive) -> c_int;
    fn archive_read_next_header(a: *mut RawArchive, entry: *mut *mut RawEntry) -> c_int;
    fn archive_read_data_skip(a: *mut RawArchive) -> c_int;
    fn archive_read_data(a: *mut RawArchive, buff: *mut c_void, len: usize) -> isize;
    fn archive_error_string(a: *mut RawArchive) -> *const c_char;

    fn archive_entry_pathname_utf8(entry: *mut RawEntry) -> *const c_char;
    fn archive_entry_pathname(entry: *mut RawEntry) -> *const c_char;
    fn archive_entry_filetype(entry: *mut RawEntry) -> libc::mode_t;
    fn archive_entry_size_is_set(entry: *mut RawEntry) -> c_int;
    fn archive_entry_size(entry: *mut RawEntry) -> i64;
    fn archive_entry_is_encrypted(entry: *mut RawEntry) -> c_int;
    fn archive_entry_symlink(entry: *mut RawEntry) -> *const c_char;
    fn archive_entry_hardlink(entry: *mut RawEntry) -> *const c_char;
}

static LOCALE_INIT: Once = Once::new();

fn init_utf8_locale() {
    LOCALE_INIT.call_once(|| unsafe {
        let current = libc::setlocale(libc::LC_CTYPE, ptr::null());
        let ascii_only =
            current.is_null() || matches!(CStr::from_ptr(current).to_bytes(), b"C" | b"POSIX");
        if ascii_only && libc::setlocale(libc::LC_CTYPE, c"C.UTF-8".as_ptr()).is_null() {
            libc::setlocale(libc::LC_CTYPE, c"".as_ptr());
        }
    });
}

struct ArchiveHandle(*mut RawArchive);

impl Drop for ArchiveHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                archive_read_free(self.0);
            }
        }
    }
}

struct CallbackState<'a> {
    file: &'a File,
    len: u64,
    heartbeat: Option<&'a Heartbeat>,
    buf: Box<[u8]>,
    error: Option<io::Error>,
}

unsafe extern "C" fn read_cb(
    _a: *mut RawArchive,
    client_data: *mut c_void,
    out_buf: *mut *const c_void,
) -> isize {
    let state = unsafe { &mut *(client_data as *mut CallbackState<'_>) };
    let mut file = state.file;
    match file.read(&mut state.buf) {
        Ok(n) => {
            if let Some(heartbeat) = state.heartbeat
                && let Err(error) = heartbeat.pulse()
            {
                state.error = Some(error);
                return -1;
            }
            unsafe {
                *out_buf = state.buf.as_ptr().cast();
            }
            n as isize
        }
        Err(error) => {
            state.error = Some(error);
            -1
        }
    }
}

unsafe extern "C" fn skip_cb(_a: *mut RawArchive, client_data: *mut c_void, request: i64) -> i64 {
    if request <= 0 {
        return 0;
    }
    let state = unsafe { &mut *(client_data as *mut CallbackState<'_>) };
    let mut file = state.file;
    let pos = match file.stream_position() {
        Ok(pos) => pos,
        Err(error) => {
            state.error = Some(error);
            return 0;
        }
    };
    let step = (request as u64).min(state.len.saturating_sub(pos));
    if step == 0 {
        return 0;
    }
    match file.seek(SeekFrom::Current(step as i64)) {
        Ok(_) => {
            if let Some(heartbeat) = state.heartbeat
                && let Err(error) = heartbeat.pulse()
            {
                state.error = Some(error);
                return -1;
            }
            step as i64
        }
        Err(error) => {
            state.error = Some(error);
            0
        }
    }
}

unsafe extern "C" fn seek_cb(
    _a: *mut RawArchive,
    client_data: *mut c_void,
    offset: i64,
    whence: c_int,
) -> i64 {
    let state = unsafe { &mut *(client_data as *mut CallbackState<'_>) };
    let target = match whence {
        libc::SEEK_SET => {
            if offset < 0 {
                return -1;
            }
            SeekFrom::Start(offset as u64)
        }
        libc::SEEK_CUR => SeekFrom::Current(offset),
        libc::SEEK_END => SeekFrom::End(offset),
        _ => return -1,
    };
    let mut file = state.file;
    match file.seek(target) {
        Ok(pos) => {
            if let Some(heartbeat) = state.heartbeat
                && let Err(error) = heartbeat.pulse()
            {
                state.error = Some(error);
                return -1;
            }
            pos as i64
        }
        Err(error) => {
            state.error = Some(error);
            -1
        }
    }
}

struct LibArchive<'a> {
    // Dropped first so archive_read_free completes before CallbackState is freed.
    handle: ArchiveHandle,
    state: Box<CallbackState<'a>>,
}

impl<'a> LibArchive<'a> {
    fn open(
        file: &'a File,
        len: u64,
        format: ArchiveFormat,
        heartbeat: Option<&'a Heartbeat>,
    ) -> Result<Self> {
        init_utf8_locale();
        let raw = unsafe { archive_read_new() };
        ensure!(!raw.is_null(), "Не удалось инициализировать чтение архива");
        let handle = ArchiveHandle(raw);

        let check = |rc: c_int| -> Result<()> {
            if rc == ARCHIVE_OK || rc == ARCHIVE_WARN {
                Ok(())
            } else {
                Err(anyhow::anyhow!(
                    "{}",
                    raw_error(handle.0, "Ошибка libarchive")
                ))
            }
        };

        unsafe {
            match format {
                ArchiveFormat::Tar => {
                    check(archive_read_support_format_tar(handle.0))?;
                    let _ = archive_read_set_options(handle.0, c"tar:hdrcharset=UTF-8".as_ptr());
                }
                ArchiveFormat::TarGz => {
                    check(archive_read_support_filter_gzip(handle.0))?;
                    check(archive_read_support_format_tar(handle.0))?;
                    let _ = archive_read_set_options(handle.0, c"tar:hdrcharset=UTF-8".as_ptr());
                }
                ArchiveFormat::TarBz2 => {
                    check(archive_read_support_filter_bzip2(handle.0))?;
                    check(archive_read_support_format_tar(handle.0))?;
                    let _ = archive_read_set_options(handle.0, c"tar:hdrcharset=UTF-8".as_ptr());
                }
                ArchiveFormat::TarXz => {
                    check(archive_read_support_filter_xz(handle.0))?;
                    check(archive_read_support_format_tar(handle.0))?;
                    let _ = archive_read_set_options(handle.0, c"tar:hdrcharset=UTF-8".as_ptr());
                }
                ArchiveFormat::TarZst => {
                    check(archive_read_support_filter_zstd(handle.0))?;
                    check(archive_read_support_format_tar(handle.0))?;
                    let _ = archive_read_set_options(handle.0, c"tar:hdrcharset=UTF-8".as_ptr());
                }
                ArchiveFormat::SevenZ => {
                    check(archive_read_support_format_7zip(handle.0))?;
                }
                ArchiveFormat::Rar => {
                    check(archive_read_support_format_rar(handle.0))?;
                    check(archive_read_support_format_rar5(handle.0))?;
                    let _ = archive_read_set_options(handle.0, c"rar:hdrcharset=UTF-8".as_ptr());
                }
                ArchiveFormat::Zip => bail!("ZIP обрабатывается встроенным модулем"),
            }
        }

        let mut state = Box::new(CallbackState {
            file,
            len,
            heartbeat,
            buf: vec![0u8; 65536].into_boxed_slice(),
            error: None,
        });
        let data_ptr = (&mut *state as *mut CallbackState<'a>).cast::<c_void>();
        unsafe {
            check(archive_read_set_read_callback(handle.0, read_cb))?;
            check(archive_read_set_skip_callback(handle.0, skip_cb))?;
            check(archive_read_set_seek_callback(handle.0, seek_cb))?;
            check(archive_read_set_callback_data(handle.0, data_ptr))?;
        }
        let mut archive = Self { handle, state };
        let rc = unsafe { archive_read_open1(archive.handle.0) };
        if rc != ARCHIVE_OK && rc != ARCHIVE_WARN {
            return Err(archive.last_error("Не удалось открыть архив"));
        }
        Ok(archive)
    }

    fn last_error(&mut self, fallback: &str) -> anyhow::Error {
        if let Some(error) = self.state.error.take() {
            return error.into();
        }
        let message = raw_error(self.handle.0, fallback);
        let lower = message.to_ascii_lowercase();
        if lower.contains("passphrase") || lower.contains("password") || lower.contains("encrypt") {
            anyhow::anyhow!("Архив защищён паролем: {message}")
        } else {
            anyhow::anyhow!("{message}")
        }
    }
}

fn raw_error(raw: *mut RawArchive, fallback: &str) -> String {
    let ptr = unsafe { archive_error_string(raw) };
    if ptr.is_null() {
        fallback.to_owned()
    } else {
        unsafe { CStr::from_ptr(ptr) }
            .to_string_lossy()
            .into_owned()
    }
}

unsafe fn entry_name(entry: *mut RawEntry) -> Option<String> {
    let utf8 = unsafe { archive_entry_pathname_utf8(entry) };
    let ptr = if !utf8.is_null() {
        utf8
    } else {
        unsafe { archive_entry_pathname(entry) }
    };
    if ptr.is_null() {
        return None;
    }
    let name = unsafe { CStr::from_ptr(ptr) };
    Some(name.to_string_lossy().into_owned())
}

unsafe fn is_regular_entry(entry: *mut RawEntry) -> bool {
    let ftype = unsafe { archive_entry_filetype(entry) } & AE_IFMT;
    (ftype == AE_IFREG || ftype == 0)
        && unsafe { archive_entry_symlink(entry) }.is_null()
        && unsafe { archive_entry_hardlink(entry) }.is_null()
}

fn stream_libarchive_entries(
    path: &Path,
    format: ArchiveFormat,
    heartbeat: &Heartbeat,
    mut on_entry: impl FnMut(usize, &str, &str) -> Result<()>,
) -> Result<String> {
    let file = File::open(path)?;
    let meta = file.metadata()?;
    let before = fingerprint(&meta);
    let mut archive = LibArchive::open(&file, meta.len(), format, Some(heartbeat))?;
    let mut ordinal = 0usize;
    loop {
        heartbeat.pulse()?;
        let mut entry: *mut RawEntry = ptr::null_mut();
        let rc = unsafe { archive_read_next_header(archive.handle.0, &mut entry) };
        match rc {
            ARCHIVE_EOF => break,
            ARCHIVE_OK | ARCHIVE_WARN => {}
            _ => return Err(archive.last_error("Не удалось прочитать содержимое архива")),
        }
        let index = ordinal;
        ordinal += 1;
        if unsafe { is_regular_entry(entry) }
            && let Some(raw_name) = unsafe { entry_name(entry) }
            && !raw_name.ends_with(['/', '\\'])
        {
            let name = normalize_member(&raw_name);
            if !name.is_empty() && name != "." {
                let folded = fold(&name);
                on_entry(index, &name, &folded)?;
            }
        }
    }
    drop(archive);
    ensure!(
        before == fingerprint(&file.metadata()?) && before == fingerprint(&fs::metadata(path)?),
        "Архив изменился во время чтения"
    );
    Ok(before)
}

fn extract_libarchive(
    archive_path: &Path,
    format: ArchiveFormat,
    ordinal: usize,
    member: &str,
    stamp: &str,
    destination: &Path,
) -> Result<()> {
    let file = File::open(archive_path)?;
    let meta = file.metadata()?;
    ensure!(
        fingerprint(&meta) == stamp,
        "Архив изменился. Обновите индекс"
    );
    let mut archive = LibArchive::open(&file, meta.len(), format, None)?;
    let mut index = 0usize;
    let mut found = false;
    let mut output =
        tempfile::NamedTempFile::new_in(destination.parent().context("Нет папки назначения")?)?;

    loop {
        let mut entry: *mut RawEntry = ptr::null_mut();
        let rc = unsafe { archive_read_next_header(archive.handle.0, &mut entry) };
        match rc {
            ARCHIVE_EOF => break,
            ARCHIVE_OK | ARCHIVE_WARN => {}
            _ => return Err(archive.last_error("Не удалось прочитать архив")),
        }
        if index < ordinal {
            let skip_rc = unsafe { archive_read_data_skip(archive.handle.0) };
            if skip_rc != ARCHIVE_OK && skip_rc != ARCHIVE_WARN {
                return Err(archive.last_error("Не удалось перейти к выбранному файлу"));
            }
            index += 1;
            continue;
        }
        let raw_name = unsafe { entry_name(entry) }.unwrap_or_default();
        ensure!(
            normalize_member(&raw_name) == member && unsafe { is_regular_entry(entry) },
            "Выбранный элемент не является обычным файлом"
        );
        ensure!(
            unsafe { archive_entry_is_encrypted(entry) } == 0,
            "Файл защищён паролем"
        );
        let expected_size = if unsafe { archive_entry_size_is_set(entry) } != 0 {
            let size = unsafe { archive_entry_size(entry) };
            ensure!(size >= 0, "Некорректный размер файла в архиве");
            Some(size as u64)
        } else {
            None
        };
        let mut buffer = vec![0u8; 65536];
        let mut copied = 0u64;
        loop {
            let read = unsafe {
                archive_read_data(archive.handle.0, buffer.as_mut_ptr().cast(), buffer.len())
            };
            if read == 0 {
                break;
            }
            if read < 0 {
                let error = archive.last_error("Не удалось извлечь файл");
                bail!("Не удалось извлечь файл (пароль или неподдерживаемое сжатие): {error}");
            }
            let chunk = read as usize;
            copied = copied.saturating_add(chunk as u64);
            if let Some(limit) = expected_size {
                ensure!(copied <= limit, "Размер извлечённого файла не совпадает");
            }
            output.write_all(&buffer[..chunk])?;
        }
        if let Some(limit) = expected_size {
            ensure!(copied == limit, "Размер извлечённого файла не совпадает");
        }
        found = true;
        break;
    }

    drop(archive);
    ensure!(found, "Файл не найден в архиве. Обновите индекс");
    ensure!(
        fingerprint(&file.metadata()?) == stamp
            && fingerprint(&fs::metadata(archive_path)?) == stamp,
        "Архив изменился во время извлечения"
    );
    output.flush()?;
    output.persist_noclobber(destination)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::CString;

    #[test]
    fn detects_all_supported_archive_extensions() {
        for (path, expected) in [
            ("/a/file.ZIP", Some(ArchiveFormat::Zip)),
            ("/a/file.7z", Some(ArchiveFormat::SevenZ)),
            ("/a/file.RAR", Some(ArchiveFormat::Rar)),
            ("/a/file.tar", Some(ArchiveFormat::Tar)),
            ("/a/file.tar.gz", Some(ArchiveFormat::TarGz)),
            ("/a/file.tgz", Some(ArchiveFormat::TarGz)),
            ("/a/file.tar.bz2", Some(ArchiveFormat::TarBz2)),
            ("/a/file.tar.xz", Some(ArchiveFormat::TarXz)),
            ("/a/file.txz", Some(ArchiveFormat::TarXz)),
            ("/a/file.tar.zst", Some(ArchiveFormat::TarZst)),
            ("/a/file.tzst", Some(ArchiveFormat::TarZst)),
            ("/a/.zip", None),
            ("/a/.tar.gz", None),
            ("/a/file.txt", None),
        ] {
            assert_eq!(detect_archive(Path::new(path)), expected, "{path}");
        }
    }

    #[link(name = "archive")]
    unsafe extern "C" {
        fn archive_write_new() -> *mut RawArchive;
        fn archive_write_free(a: *mut RawArchive) -> c_int;
        fn archive_write_close(a: *mut RawArchive) -> c_int;
        fn archive_write_set_format_pax_restricted(a: *mut RawArchive) -> c_int;
        fn archive_write_set_format_7zip(a: *mut RawArchive) -> c_int;
        fn archive_write_add_filter_gzip(a: *mut RawArchive) -> c_int;
        fn archive_write_add_filter_bzip2(a: *mut RawArchive) -> c_int;
        fn archive_write_add_filter_xz(a: *mut RawArchive) -> c_int;
        fn archive_write_add_filter_zstd(a: *mut RawArchive) -> c_int;
        fn archive_write_open_filename(a: *mut RawArchive, filename: *const c_char) -> c_int;
        fn archive_write_header(a: *mut RawArchive, entry: *mut RawEntry) -> c_int;
        fn archive_write_data(a: *mut RawArchive, data: *const c_void, size: usize) -> isize;

        fn archive_entry_new() -> *mut RawEntry;
        fn archive_entry_free(entry: *mut RawEntry);
        fn archive_entry_set_pathname_utf8(entry: *mut RawEntry, path: *const c_char);
        fn archive_entry_set_size(entry: *mut RawEntry, size: i64);
        fn archive_entry_set_filetype(entry: *mut RawEntry, filetype: libc::mode_t);
        fn archive_entry_set_perm(entry: *mut RawEntry, perm: libc::mode_t);
    }

    fn write_libarchive_fixture(
        dest: &Path,
        format: ArchiveFormat,
        files: &[(&str, &[u8])],
    ) -> Result<()> {
        init_utf8_locale();
        let a = unsafe { archive_write_new() };
        ensure!(!a.is_null(), "archive_write_new failed");
        let res = (|| -> Result<()> {
            unsafe {
                match format {
                    ArchiveFormat::Tar => {
                        ensure!(archive_write_set_format_pax_restricted(a) == ARCHIVE_OK);
                    }
                    ArchiveFormat::TarGz => {
                        ensure!(matches!(
                            archive_write_add_filter_gzip(a),
                            ARCHIVE_OK | ARCHIVE_WARN
                        ));
                        ensure!(archive_write_set_format_pax_restricted(a) == ARCHIVE_OK);
                    }
                    ArchiveFormat::TarBz2 => {
                        ensure!(matches!(
                            archive_write_add_filter_bzip2(a),
                            ARCHIVE_OK | ARCHIVE_WARN
                        ));
                        ensure!(archive_write_set_format_pax_restricted(a) == ARCHIVE_OK);
                    }
                    ArchiveFormat::TarXz => {
                        ensure!(matches!(
                            archive_write_add_filter_xz(a),
                            ARCHIVE_OK | ARCHIVE_WARN
                        ));
                        ensure!(archive_write_set_format_pax_restricted(a) == ARCHIVE_OK);
                    }
                    ArchiveFormat::TarZst => {
                        ensure!(matches!(
                            archive_write_add_filter_zstd(a),
                            ARCHIVE_OK | ARCHIVE_WARN
                        ));
                        ensure!(archive_write_set_format_pax_restricted(a) == ARCHIVE_OK);
                    }
                    ArchiveFormat::SevenZ => {
                        ensure!(archive_write_set_format_7zip(a) == ARCHIVE_OK);
                    }
                    _ => bail!("unsupported writer format"),
                }
                let cpath = CString::new(dest.to_str().context("utf-8 path")?)?;
                let open_rc = archive_write_open_filename(a, cpath.as_ptr());
                ensure!(open_rc == ARCHIVE_OK);
                for (name, data) in files {
                    let entry = archive_entry_new();
                    ensure!(!entry.is_null());
                    let cname = CString::new(*name)?;
                    archive_entry_set_pathname_utf8(entry, cname.as_ptr());
                    archive_entry_set_size(entry, data.len() as i64);
                    archive_entry_set_filetype(entry, AE_IFREG);
                    archive_entry_set_perm(entry, 0o644);
                    let hdr = archive_write_header(a, entry);
                    archive_entry_free(entry);
                    ensure!(hdr == ARCHIVE_OK, "{}", raw_error(a, "write header"));
                    if !data.is_empty() {
                        let written = archive_write_data(a, data.as_ptr().cast(), data.len());
                        ensure!(written == data.len() as isize);
                    }
                }
                ensure!(archive_write_close(a) == ARCHIVE_OK);
            }
            Ok(())
        })();
        unsafe {
            archive_write_free(a);
        }
        res
    }

    fn crc32(data: &[u8]) -> u32 {
        let mut crc = 0xFFFF_FFFFu32;
        for &byte in data {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                let mask = (crc & 1).wrapping_neg();
                crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
            }
        }
        !crc
    }

    fn push_vint(out: &mut Vec<u8>, mut value: u64) {
        loop {
            let mut byte = (value & 0x7F) as u8;
            value >>= 7;
            if value != 0 {
                byte |= 0x80;
            }
            out.push(byte);
            if value == 0 {
                break;
            }
        }
    }

    fn push_rar5_block(out: &mut Vec<u8>, body: &[u8], data: &[u8]) {
        let mut size_vint = Vec::new();
        push_vint(&mut size_vint, body.len() as u64);
        let mut crc_input = Vec::with_capacity(size_vint.len() + body.len());
        crc_input.extend_from_slice(&size_vint);
        crc_input.extend_from_slice(body);
        out.extend_from_slice(&crc32(&crc_input).to_le_bytes());
        out.extend_from_slice(&crc_input);
        out.extend_from_slice(data);
    }

    fn write_rar5_fixture(dest: &Path, files: &[(&str, &[u8])]) -> Result<()> {
        let mut out = Vec::new();
        out.extend_from_slice(&[0x52, 0x61, 0x72, 0x21, 0x1A, 0x07, 0x01, 0x00]);
        let mut main = Vec::new();
        push_vint(&mut main, 1); // Main header
        push_vint(&mut main, 0); // Header flags
        push_vint(&mut main, 0); // Archive flags
        push_rar5_block(&mut out, &main, &[]);

        for (name, data) in files {
            let mut body = Vec::new();
            push_vint(&mut body, 2); // File header
            push_vint(&mut body, 0x0002); // Data area present
            push_vint(&mut body, data.len() as u64); // Data size
            push_vint(&mut body, 0x0004); // File flags: CRC32 present
            push_vint(&mut body, data.len() as u64); // Unpacked size
            push_vint(&mut body, 0o644); // Attributes
            body.extend_from_slice(&crc32(data).to_le_bytes());
            push_vint(&mut body, 0); // Compression info: stored (method 0)
            push_vint(&mut body, 1); // Host OS: Unix
            push_vint(&mut body, name.len() as u64);
            body.extend_from_slice(name.as_bytes());
            push_rar5_block(&mut out, &body, data);
        }

        let mut end = Vec::new();
        push_vint(&mut end, 5); // End of archive header
        push_vint(&mut end, 0); // Header flags
        push_vint(&mut end, 0); // End flags
        push_rar5_block(&mut out, &end, &[]);
        fs::write(dest, out)?;
        Ok(())
    }

    fn collect_entries(
        path: &Path,
        format: ArchiveFormat,
        heartbeat: &Heartbeat,
    ) -> Result<(String, Vec<(usize, String)>)> {
        let mut entries = Vec::new();
        let stamp = stream_entries(path, format, heartbeat, |ordinal, name, _| {
            entries.push((ordinal, name.to_owned()));
            Ok(())
        })?;
        Ok((stamp, entries))
    }

    #[test]
    fn indexes_and_extracts_tar_variants_7z_and_rar5() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let heartbeat = Heartbeat::new(&temp.path().join("heartbeat"));
        let sample = [
            ("./Папка/Первый.txt", b"first file".as_slice()),
            ("Документы/Отчёт.pdf", b"cyrillic report payload".as_slice()),
        ];

        for (filename, format) in [
            ("plain.tar", ArchiveFormat::Tar),
            ("gzip.tar.gz", ArchiveFormat::TarGz),
            ("bzip.tar.bz2", ArchiveFormat::TarBz2),
            ("xz.tar.xz", ArchiveFormat::TarXz),
            ("zstd.tar.zst", ArchiveFormat::TarZst),
            ("bundle.7z", ArchiveFormat::SevenZ),
        ] {
            let path = temp.path().join(filename);
            write_libarchive_fixture(&path, format, &sample)?;
            let (stamp, entries) = collect_entries(&path, format, &heartbeat)?;
            assert_eq!(entries.len(), 2, "{filename}");
            assert_eq!(entries[0].1, "Папка/Первый.txt");
            assert_eq!(entries[1].1, "Документы/Отчёт.pdf");
            let dest = temp.path().join(format!("out-{filename}.pdf"));
            extract_member(&path, format, entries[1].0, &entries[1].1, &stamp, &dest)?;
            assert_eq!(fs::read(&dest)?, b"cyrillic report payload");
        }

        let rar_path = temp.path().join("notes.rar");
        write_rar5_fixture(
            &rar_path,
            &[
                ("Заметки/Один.txt", b"rar first"),
                ("Документы/Отчёт.pdf", b"rar5 cyrillic payload"),
            ],
        )?;
        let (stamp, entries) = collect_entries(&rar_path, ArchiveFormat::Rar, &heartbeat)?;
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[1].1, "Документы/Отчёт.pdf");
        let rar_dest = temp.path().join("out-rar.pdf");
        extract_member(
            &rar_path,
            ArchiveFormat::Rar,
            entries[1].0,
            &entries[1].1,
            &stamp,
            &rar_dest,
        )?;
        assert_eq!(fs::read(&rar_dest)?, b"rar5 cyrillic payload");
        Ok(())
    }

    #[test]
    fn scan_search_and_extract_work_end_to_end_across_formats() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("archives");
        fs::create_dir(&root)?;
        write_libarchive_fixture(
            &root.join("backup.tar.gz"),
            ArchiveFormat::TarGz,
            &[("./Счета/Апрель.pdf", b"tar-gz-data")],
        )?;
        write_libarchive_fixture(
            &root.join("project.tar.zst"),
            ArchiveFormat::TarZst,
            &[("Код/Модуль.rs", b"fn main() {}")],
        )?;
        write_libarchive_fixture(
            &root.join("photos.7z"),
            ArchiveFormat::SevenZ,
            &[("Альбом/Отчёт.pdf", b"7z-payload")],
        )?;
        write_rar5_fixture(
            &root.join("docs.rar"),
            &[("Договор/Отчёт.pdf", b"rar5-payload")],
        )?;
        fs::write(root.join("broken.7z"), b"not a valid 7z")?;

        let mut db = crate::initialize(&temp.path().join("index.sqlite3"))?;
        let id = crate::add_source(&db, root.to_str().unwrap())?;
        let heartbeat = temp.path().join("heartbeat");
        crate::scan(&mut db, id, None, &heartbeat)?;

        let report = crate::report::read(&db, id)?.unwrap();
        assert!(report.contains("Архивов: 5"));
        assert!(report.contains("Ошибок: 1") && report.contains("broken.7z"));

        let hits = crate::search_scoped(
            &db,
            "отчет *.pdf",
            &crate::SearchScope {
                source: Some(id),
                kind: crate::SearchKind::Archives,
                ..Default::default()
            },
            0,
        )?
        .0;
        assert_eq!(hits.len(), 2);

        for (suffix, expected) in [
            ("photos.7z", b"7z-payload".as_slice()),
            ("docs.rar", b"rar5-payload".as_slice()),
        ] {
            let hit = hits
                .iter()
                .find(|h| h.archive.ends_with(suffix))
                .expect("archive hit");
            let out = temp.path().join(format!("ext-{}", hit.ordinal));
            crate::extract(
                Path::new(&hit.archive),
                hit.ordinal,
                &hit.member,
                &hit.stamp,
                None,
                &out,
            )?;
            assert_eq!(fs::read(&out)?, expected);
            fs::remove_file(&out)?;
        }

        let tar_hit = crate::search_scoped(
            &db,
            "апрель",
            &crate::SearchScope {
                source: Some(id),
                kind: crate::SearchKind::Archives,
                ..Default::default()
            },
            0,
        )?
        .0
        .remove(0);
        assert_eq!(tar_hit.member, "Счета/Апрель.pdf");
        let tar_out = temp.path().join("tar-out.pdf");
        crate::extract(
            Path::new(&tar_hit.archive),
            tar_hit.ordinal,
            &tar_hit.member,
            &tar_hit.stamp,
            None,
            &tar_out,
        )?;
        assert_eq!(fs::read(&tar_out)?, b"tar-gz-data");
        Ok(())
    }
}
