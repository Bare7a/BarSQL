use std::collections::HashSet;
use std::io::Read;
use std::path::{Path, PathBuf};

use barsql_core::{ExtensionFailure, ExtensionFile, QueryError};
use rusqlite::{Connection, LoadExtensionGuard};

use super::lite_error;

// SQLite reports most mistakes as a missing file, so the common ones are checked first. Returns each function an
// extension added, with the extension's name.
pub(super) fn load(conn: &Connection, files: &[ExtensionFile]) -> Result<Vec<(String, String)>, QueryError> {
    let mut added = Vec::new();
    if files.is_empty() {
        return Ok(added);
    }
    let mut known = function_names(conn)?;
    for ExtensionFile { path, entry_point, .. } in files {
        let failure = |reason, entry_point| ExtensionFailure { path: path.clone(), reason, entry_point };
        let fail = |reason: String| QueryError::from(failure(reason, false));
        let file = resolve(Path::new(path)).ok_or_else(|| fail("file not found".into()))?;
        if let Some(reason) = mismatch(&file) {
            return Err(fail(reason));
        }
        #[cfg(unix)]
        let _library = Library::open(&file).map_err(|reason| fail(with_quarantine_hint(&file, reason)))?;
        let named = Some(entry_point.as_str()).filter(|name| !name.is_empty());
        // SAFETY: the user chose this library. Loading is on only for this call, so SQL can't load anything later.
        let loaded = unsafe {
            let _guard = LoadExtensionGuard::new(conn).map_err(|err| lite_error(&err))?;
            conn.load_extension(&file, named)
        };
        if let Err(err) = loaded {
            let (reason, entry_point) = load_failure(&file, named, &err);
            return Err(failure(reason, entry_point).into());
        }
        let source = file.file_stem().map(|stem| stem.to_string_lossy().into_owned()).unwrap_or_default();
        for name in function_names(conn)? {
            if known.insert(name.clone()) {
                added.push((name, source.clone()));
            }
        }
    }
    Ok(added)
}

fn function_names(conn: &Connection) -> Result<HashSet<String>, QueryError> {
    let mut statement =
        conn.prepare("SELECT DISTINCT lower(name) FROM pragma_function_list").map_err(|err| lite_error(&err))?;
    statement.query_map([], |row| row.get(0)).and_then(Iterator::collect).map_err(|err| lite_error(&err))
}

// cr-sqlite keeps statements open until finalized, which stops the connection from closing.
pub(super) fn finalize(conn: &Connection) {
    let _ = conn.query_row("SELECT crsql_finalize()", [], |_| Ok(()));
}

// Like SQLite, tries the platform's suffix too, so one setting can serve every OS.
fn resolve(path: &Path) -> Option<PathBuf> {
    if path.is_file() {
        return Some(path.to_path_buf());
    }
    let mut suffixed = path.as_os_str().to_owned();
    suffixed.push(".");
    suffixed.push(std::env::consts::DLL_EXTENSION);
    Some(PathBuf::from(suffixed)).filter(|path| path.is_file())
}

fn mismatch(file: &Path) -> Option<String> {
    let mut header = Vec::new();
    let len = std::fs::File::open(file).and_then(|mut file| {
        file.by_ref().take(4096).read_to_end(&mut header)?;
        Ok(file.metadata()?.len())
    });
    match len {
        Ok(len) => mismatched(&header).or_else(|| cut_short(&header, len)),
        Err(err) => Some(err.to_string()),
    }
}

// A CPU the table doesn't know is left for the loader to judge.
fn mismatched(header: &[u8]) -> Option<String> {
    let Some((format, cpus)) = built_for(header) else { return Some("not a shared library".into()) };
    let own = own_format();
    if format != own {
        return Some(format!("built for {}, not {}", format.os(), own.os()));
    }
    let arch = std::env::consts::ARCH;
    let cpus: Vec<&str> = cpus.into_iter().collect::<Option<_>>().filter(|_| cpu(|c| c.name == arch).is_some())?;
    (!cpus.contains(&arch)).then(|| format!("built for {}, but BarSQL runs on {arch}", cpus.join(" and ")))
}

// glibc maps segments without checking them against the file, so loading a cut-short library would end in a SIGBUS.
fn cut_short(header: &[u8], len: u64) -> Option<String> {
    let [0x7f, b'E', b'L', b'F', class, data, ..] = *header else { return None };
    // Where e_phoff, e_phnum, and a program header's p_offset and p_filesz sit, a header's size, and a word's width.
    let (phoff, phnum, offset, filesz, entry, word) = match class {
        1 => (28, 44, 4, 16, 32, 4),
        2 => (32, 56, 8, 32, 56, 8),
        _ => return None,
    };
    let int = |bytes: &[u8]| {
        let mut raw = [0; 8];
        raw[..bytes.len()].copy_from_slice(bytes);
        if data == 2 {
            raw[..bytes.len()].reverse();
        }
        u64::from_le_bytes(raw)
    };
    let start = usize::try_from(int(header.get(phoff..phoff + word)?)).ok()?;
    let table = header.get(start..)?;
    let count = int(header.get(phnum..phnum + 2)?) as usize;
    let field = |segment: &[u8], at: usize| int(&segment[at..at + word]);
    let end = |segment: &[u8]| field(segment, offset).saturating_add(field(segment, filesz));
    let past_the_end = table.chunks_exact(entry).take(count).any(|segment| end(segment) > len);
    past_the_end.then(|| "the file is incomplete; download or copy it again".into())
}

// Only a hint after a failed load: Mach-O can store exported names in pieces.
fn missing_entry_point(file: &Path, named: Option<&str>, bytes: &[u8]) -> Option<String> {
    let has = |name: &str| bytes.windows(name.len()).any(|window| window == name.as_bytes());
    if let Some(name) = named {
        return (!has(name)).then(|| format!("no {name} entry point; check the spelling"));
    }
    let default = default_entry_point(file);
    let found = has("sqlite3_extension_init") || has(&default) || has(&entry_point(file, true));
    (!found).then(|| format!("no {default} entry point; set the right one or give the file back its original name"))
}

// What SQLite looks for when none is set, after sqlite3_extension_init.
pub fn default_entry_point(file: &Path) -> String {
    entry_point(file, false)
}

// SQLite's own rule: sqlite3_, the file name's letters (or letters and digits) before the first dot, minus "lib".
fn entry_point(file: &Path, digits: bool) -> String {
    let name = file.file_name().map(|name| name.to_string_lossy()).unwrap_or_default();
    let name = match name.get(..3) {
        Some(lib) if lib.eq_ignore_ascii_case("lib") => &name[3..],
        _ => &name,
    };
    let stem: String = name
        .chars()
        .take_while(|c| *c != '.')
        .filter(|c| c.is_ascii_alphabetic() || (digits && c.is_ascii_digit()))
        .map(|c| c.to_ascii_lowercase())
        .collect();
    format!("sqlite3_{stem}_init")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Format {
    Elf,
    MachO,
    Pe,
}

impl Format {
    fn os(self) -> &'static str {
        match self {
            Self::Elf => "Linux",
            Self::MachO => "macOS",
            Self::Pe => "Windows",
        }
    }
}

fn own_format() -> Format {
    if cfg!(target_os = "macos") {
        Format::MachO
    } else if cfg!(windows) {
        Format::Pe
    } else {
        Format::Elf
    }
}

// Named as std::env::consts::ARCH names them.
struct Cpu {
    name: &'static str,
    elf: u16,
    pe: u16,
    mach: u32,
}

const CPUS: [Cpu; 4] = [
    Cpu { name: "x86_64", elf: 62, pe: 0x8664, mach: 0x0100_0007 },
    Cpu { name: "aarch64", elf: 183, pe: 0xaa64, mach: 0x0100_000c },
    Cpu { name: "x86", elf: 3, pe: 0x14c, mach: 7 },
    Cpu { name: "arm", elf: 40, pe: 0x1c4, mach: 12 },
];

fn cpu(matches: impl Fn(&Cpu) -> bool) -> Option<&'static str> {
    CPUS.iter().find(|cpu| matches(cpu)).map(|cpu| cpu.name)
}

fn built_for(bytes: &[u8]) -> Option<(Format, Vec<Option<&'static str>>)> {
    let u16_at = |at: usize, big: bool| {
        let raw = bytes.get(at..at + 2)?.try_into().ok()?;
        Some(if big { u16::from_be_bytes(raw) } else { u16::from_le_bytes(raw) })
    };
    let u32_at = |at: usize, big: bool| {
        let raw = bytes.get(at..at + 4)?.try_into().ok()?;
        Some(if big { u32::from_be_bytes(raw) } else { u32::from_le_bytes(raw) })
    };
    match bytes.get(..4)? {
        [0x7f, b'E', b'L', b'F'] => {
            let machine = u16_at(18, bytes.get(5) == Some(&2))?;
            Some((Format::Elf, vec![cpu(|c| c.elf == machine)]))
        }
        // The PE header can sit past what was read, which leaves the CPU unknown.
        [b'M', b'Z', ..] => {
            let machine = u32_at(0x3c, false).map(|pe| pe as usize).and_then(|pe| {
                (bytes.get(pe..pe + 4)? == b"PE\0\0").then_some(())?;
                u16_at(pe + 4, false)
            });
            Some((Format::Pe, vec![machine.and_then(|machine| cpu(|c| c.pe == machine))]))
        }
        [0xcf | 0xce, 0xfa, 0xed, 0xfe] => {
            let machine = u32_at(4, false)?;
            Some((Format::MachO, vec![cpu(|c| c.mach == machine)]))
        }
        [0xca, 0xfe, 0xba, wide @ (0xbe | 0xbf)] => {
            let count = u32_at(4, true)? as usize;
            // Java class files share the magic, with a version where the count would be.
            if count == 0 || count > 16 {
                return None;
            }
            let entry = if *wide == 0xbf { 32 } else { 20 };
            let machines = (0..count).map(|ix| u32_at(8 + ix * entry, true)).collect::<Option<Vec<_>>>()?;
            Some((Format::MachO, machines.into_iter().map(|machine| cpu(|c| c.mach == machine)).collect()))
        }
        _ => None,
    }
}

// On Unix the library already opened, so this is its init, or a missing entry point (true).
fn load_failure(file: &Path, named: Option<&str>, err: &rusqlite::Error) -> (String, bool) {
    let message = match err {
        rusqlite::Error::SqliteFailure(_, Some(message)) => message.clone(),
        other => other.to_string(),
    };
    if message.starts_with("error during initialization") {
        return (message, false);
    }
    match std::fs::read(file).ok().and_then(|bytes| missing_entry_point(file, named, &bytes)) {
        Some(missing) => (missing, true),
        None => (message, false),
    }
}

// Opened before SQLite loads it. A failure keeps the loader's own reason (SQLite retries with the suffix added again
// and reports only that), and SQLite's load reuses the library instead of running its initializers again.
#[cfg(unix)]
struct Library(*mut std::ffi::c_void);

#[cfg(unix)]
impl Library {
    fn open(file: &Path) -> Result<Self, String> {
        use std::ffi::{CStr, CString};
        use std::os::unix::ffi::OsStrExt;
        let name = CString::new(file.as_os_str().as_bytes()).map_err(|err| err.to_string())?;
        // SAFETY: runs the library's initializers, as SQLite's load would, with SQLite's flags.
        let handle = unsafe { libc::dlopen(name.as_ptr(), libc::RTLD_NOW | libc::RTLD_GLOBAL) };
        if !handle.is_null() {
            return Ok(Self(handle));
        }
        // SAFETY: dlerror's text stays valid until the next dl call on this thread.
        let error = unsafe { libc::dlerror() };
        match error.is_null() {
            true => Err("the library didn't load".into()),
            false => Err(clean_dlerror(&unsafe { CStr::from_ptr(error) }.to_string_lossy())),
        }
    }
}

#[cfg(unix)]
impl Drop for Library {
    fn drop(&mut self) {
        // SAFETY: a handle dlopen returned, closed once.
        unsafe { libc::dlclose(self.0) };
    }
}

// macOS lists every path it tried. The first, the file itself, carries the real reason.
#[cfg(unix)]
fn clean_dlerror(error: &str) -> String {
    let line = error.lines().next().unwrap_or(error);
    let line = match line.strip_prefix("dlopen(") {
        Some(rest) => rest.split_once("): ").map_or(line, |(_, rest)| rest),
        None => line,
    };
    let Some((_, rest)) = line.strip_prefix("tried: '").and_then(|rest| rest.split_once("' (")) else {
        return line.to_string();
    };
    match rest.split_once("), '") {
        Some((reason, _)) => reason.to_string(),
        None => rest.strip_suffix(')').unwrap_or(rest).to_string(),
    }
}

// Gatekeeper's refusal of a downloaded library reads as a code signature problem.
#[cfg(target_os = "macos")]
fn with_quarantine_hint(file: &Path, reason: String) -> String {
    match reason.contains("code signature") && quarantined(file) {
        true => format!("{reason}. macOS blocks it as a download until xattr -d com.apple.quarantine clears it"),
        false => reason,
    }
}

#[cfg(target_os = "macos")]
fn quarantined(file: &Path) -> bool {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let Ok(name) = CString::new(file.as_os_str().as_bytes()) else { return false };
    // SAFETY: a size query, with no buffer to fill.
    unsafe { libc::getxattr(name.as_ptr(), c"com.apple.quarantine".as_ptr(), std::ptr::null_mut(), 0, 0, 0) >= 0 }
}

#[cfg(all(unix, not(target_os = "macos")))]
fn with_quarantine_hint(_: &Path, reason: String) -> String {
    reason
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use barsql_core::ExtensionFile;

    use super::{
        Format, built_for, cut_short, default_entry_point, entry_point, load, mismatched, missing_entry_point,
        own_format, resolve,
    };

    fn elf(machine: u16) -> Vec<u8> {
        let mut bytes = vec![0x7f, b'E', b'L', b'F', 2, 1];
        bytes.resize(18, 0);
        bytes.extend(machine.to_le_bytes());
        bytes
    }

    fn mach(cpu: u32) -> Vec<u8> {
        [[0xcf, 0xfa, 0xed, 0xfe], cpu.to_le_bytes()].concat()
    }

    fn fat(cpus: &[u32]) -> Vec<u8> {
        let mut bytes = [[0xca, 0xfe, 0xba, 0xbe], (cpus.len() as u32).to_be_bytes()].concat();
        for cpu in cpus {
            bytes.extend(cpu.to_be_bytes());
            bytes.extend([0; 16]);
        }
        bytes
    }

    fn pe(machine: u16) -> Vec<u8> {
        let mut bytes = vec![b'M', b'Z'];
        bytes.resize(0x3c, 0);
        bytes.extend(0x80u32.to_le_bytes());
        bytes.resize(0x80, 0);
        bytes.extend(b"PE\0\0");
        bytes.extend(machine.to_le_bytes());
        bytes
    }

    // An ELF library whose program headers, from byte 64 on, point at these (offset, size) ranges of the file.
    fn segments(class: u8, data: u8, ranges: &[(u64, u64)]) -> Vec<u8> {
        let int = |value: u64, width: usize| match data {
            2 => value.to_be_bytes()[8 - width..].to_vec(),
            _ => value.to_le_bytes()[..width].to_vec(),
        };
        let (magic, count) = (vec![0x7f, b'E', b'L', b'F', class, data], int(ranges.len() as u64, 2));
        let mut bytes = match class {
            1 => [magic, vec![0; 22], int(64, 4), vec![0; 12], count, vec![0; 18]].concat(),
            _ => [magic, vec![0; 26], int(64, 8), vec![0; 16], count, vec![0; 6]].concat(),
        };
        for &(offset, size) in ranges {
            bytes.extend(match class {
                1 => [int(1, 4), int(offset, 4), vec![0; 8], int(size, 4), vec![0; 12]].concat(),
                _ => [int(1, 4), vec![0; 4], int(offset, 8), vec![0; 16], int(size, 8), vec![0; 16]].concat(),
            });
        }
        bytes
    }

    fn reason<T: std::fmt::Debug>(result: Result<T, barsql_core::QueryError>) -> String {
        result.unwrap_err().extension.expect("an extension failure").reason
    }

    fn listed(path: &Path) -> ExtensionFile {
        ExtensionFile { path: path.display().to_string(), ..Default::default() }
    }

    #[test]
    fn headers_name_their_format_and_cpus() {
        assert_eq!(built_for(&elf(62)), Some((Format::Elf, vec![Some("x86_64")])));
        assert_eq!(built_for(&elf(183)), Some((Format::Elf, vec![Some("aarch64")])));
        assert_eq!(built_for(&elf(243)), Some((Format::Elf, vec![None])), "RISC-V");
        assert_eq!(built_for(&mach(0x0100_000c)), Some((Format::MachO, vec![Some("aarch64")])));
        let universal = Some((Format::MachO, vec![Some("x86_64"), Some("aarch64")]));
        assert_eq!(built_for(&fat(&[0x0100_0007, 0x0100_000c])), universal);
        assert_eq!(built_for(&pe(0x8664)), Some((Format::Pe, vec![Some("x86_64")])));
        assert_eq!(built_for(&pe(0xaa64)), Some((Format::Pe, vec![Some("aarch64")])));
        assert_eq!(built_for(b"-- not a library"), None);
        assert_eq!(built_for(&[0xca, 0xfe, 0xba, 0xbe, 0, 0, 0, 52]), None, "a Java class file");
        assert_eq!(built_for(&pe(0x8664)[..0x80]), Some((Format::Pe, vec![None])), "PE header out of reach");
    }

    #[test]
    fn only_a_library_for_this_os_and_cpu_passes() {
        let own = match std::env::consts::ARCH {
            "aarch64" => (elf(183), mach(0x0100_000c), pe(0xaa64)),
            _ => (elf(62), mach(0x0100_0007), pe(0x8664)),
        };
        let native = match own_format() {
            Format::Elf => own.0,
            Format::MachO => own.1,
            Format::Pe => own.2,
        };
        assert_eq!(mismatched(&native), None);
        let other_cpu = match (own_format(), std::env::consts::ARCH) {
            (Format::Elf, "aarch64") => elf(62),
            (Format::Elf, _) => elf(183),
            (Format::MachO, "aarch64") => mach(0x0100_0007),
            (Format::MachO, _) => mach(0x0100_000c),
            (Format::Pe, "aarch64") => pe(0x8664),
            (Format::Pe, _) => pe(0xaa64),
        };
        let reason = mismatched(&other_cpu).unwrap();
        assert!(reason.ends_with(&format!(", but BarSQL runs on {}", std::env::consts::ARCH)), "{reason}");
        let other_os = if own_format() == Format::Pe { elf(62) } else { pe(0x8664) };
        assert!(mismatched(&other_os).unwrap().starts_with("built for "));
        assert_eq!(mismatched(b"plain text").as_deref(), Some("not a shared library"));
        let unknown_cpu = match own_format() {
            Format::Elf => elf(243),
            Format::MachO => mach(0x0100_0012),
            Format::Pe => pe(0x5064),
        };
        assert_eq!(mismatched(&unknown_cpu), None, "left for the loader");
    }

    #[test]
    fn segments_past_the_end_of_the_file_are_refused() {
        let cut = Some("the file is incomplete; download or copy it again");
        // Laid out like the libraries cc builds for these tests on Linux, which are 15160 bytes long.
        let mut library = segments(2, 1, &[(0, 0x4e0), (0x1000, 0x139), (0x2000, 0xcc), (0x2e68, 0x1a0)]);
        library.extend([0xff; 56]);
        assert_eq!(cut_short(&library, 15160), None, "bytes past the table aren't program headers");
        assert_eq!(cut_short(&library, 0x3008), None, "the last segment ends where the file does");
        assert_eq!(cut_short(&library, 0x3007).as_deref(), cut);
        assert_eq!(cut_short(&library, 15160 / 2).as_deref(), cut, "half the file");
        for (class, data) in [(1, 1), (2, 2)] {
            let other = segments(class, data, &[(0x1000, 0x200)]);
            assert_eq!(cut_short(&other, 0x1200), None, "class {class}, byte order {data}");
            assert_eq!(cut_short(&other, 0x11ff).as_deref(), cut, "class {class}, byte order {data}");
        }
        assert_eq!(cut_short(&elf(62), 20), None, "too short to say");
        assert_eq!(cut_short(&pe(0x8664), 1), None, "only ELF");
        assert_eq!(cut_short(&mach(0x0100_000c), 1), None, "only ELF");
    }

    #[test]
    fn entry_points_come_from_the_file_name_as_sqlite_makes_them() {
        assert_eq!(default_entry_point(Path::new("/x/crsqlite.dylib")), "sqlite3_crsqlite_init");
        assert_eq!(default_entry_point(Path::new("/usr/lib/libExample5.4.3.so")), "sqlite3_example_init");
        assert_eq!(entry_point(Path::new("/usr/lib/libExample5.4.3.so"), true), "sqlite3_example5_init");
        assert_eq!(default_entry_point(Path::new("mod_spatialite.dylib")), "sqlite3_modspatialite_init");
    }

    #[test]
    fn a_missing_entry_point_is_named() {
        let (named, renamed) = (Path::new("/x/crsqlite.dylib"), Path::new("/x/crsqlite-darwin-aarch64.dylib"));
        let library = b"..._sqlite3_crsqlite_init...";
        assert_eq!(missing_entry_point(named, None, library), None);
        assert_eq!(
            missing_entry_point(renamed, None, library).as_deref(),
            Some(
                "no sqlite3_crsqlitedarwinaarch_init entry point; set the right one or give the file back its \
                 original name"
            )
        );
        assert_eq!(missing_entry_point(renamed, None, b"sqlite3_extension_init"), None, "the default name");
        assert_eq!(missing_entry_point(renamed, Some("sqlite3_crsqlite_init"), library), None);
        assert_eq!(
            missing_entry_point(named, Some("sqlite3_crsql_init"), library).as_deref(),
            Some("no sqlite3_crsql_init entry point; check the spelling"),
            "the file's own name doesn't count once one is set"
        );
    }

    #[test]
    fn a_path_without_the_suffix_finds_the_library() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(format!("ext.{}", std::env::consts::DLL_EXTENSION));
        std::fs::write(&file, b"x").unwrap();
        assert_eq!(resolve(&file), Some(file.clone()));
        assert_eq!(resolve(&dir.path().join("ext")), Some(file));
        assert_eq!(resolve(&dir.path().join("other")), None);
    }

    #[test]
    fn failures_name_the_file_and_why() {
        let dir = tempfile::tempdir().unwrap();
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        let missing = dir.path().join("missing.dylib");
        let err = load(&conn, &[listed(&missing)]).unwrap_err();
        assert_eq!(err.message, "can't load extension missing.dylib: file not found");
        let failure = err.extension.unwrap();
        assert_eq!((failure.path, failure.reason.as_str()), (missing.display().to_string(), "file not found"));
        assert!(!failure.entry_point, "another name wouldn't help");
        let text = dir.path().join("notes.txt");
        std::fs::write(&text, "hello").unwrap();
        assert_eq!(reason(load(&conn, &[listed(&text)])), "not a shared library");
    }

    #[cfg(unix)]
    #[test]
    fn os_errors_keep_the_reason_for_the_file_itself() {
        use super::clean_dlerror;
        let mac = "dlopen(/x/c.dylib, 0x0006): tried: '/x/c.dylib' (code signature in <1> '/x/c.dylib' not valid for \
                   use in process: library load disallowed by system policy), '/System/Volumes/Preboot/Cryptexes/OS/x/\
                   c.dylib' (no such file)";
        assert_eq!(
            clean_dlerror(mac),
            "code signature in <1> '/x/c.dylib' not valid for use in process: library load disallowed by system policy"
        );
        let deps = "dlopen(/x/m.dylib, 0x0006): Library not loaded: /opt/lib/libgeos_c.1.dylib\n  Referenced from: x";
        assert_eq!(clean_dlerror(deps), "Library not loaded: /opt/lib/libgeos_c.1.dylib");
        let linux = "/lib/x86_64-linux-gnu/libc.so.6: version `GLIBC_2.38' not found (required by /x/c.so)";
        assert_eq!(clean_dlerror(linux), linux);
    }

    // Built with the C compiler the bundled SQLite already needs. Without SQLite's header, create_function is the
    // 46th routine in its table, which only grows at the end.
    #[cfg(unix)]
    fn build(dir: &Path, name: &str, body: &str) -> std::path::PathBuf {
        build_with(dir, name, "", body, &[])
    }

    #[cfg(unix)]
    fn build_with(dir: &Path, name: &str, prelude: &str, body: &str, links: &[&Path]) -> std::path::PathBuf {
        let source = dir.join(format!("{name}.c"));
        let entry = super::entry_point(&dir.join(name), false);
        let api = "typedef struct { void *before[45]; int (*create_function)(void *, const char *, int, int, void *, \
                   void (*)(void *, int, void **), void (*)(void *, int, void **), void (*)(void *)); } api_t;\n\
                   void barsql_noop(void *ctx, int argc, void **argv) {}\n";
        let code = format!("{api}{prelude}int {entry}(void *db, char **err, const api_t *api) {{ {body} }}\n");
        std::fs::write(&source, code).unwrap();
        let library = dir.join(format!("{name}.{}", std::env::consts::DLL_EXTENSION));
        let shared = if cfg!(target_os = "macos") { "-dynamiclib" } else { "-shared" };
        let status = std::process::Command::new("cc")
            .args([shared, "-fPIC", "-o"])
            .arg(&library)
            .arg(&source)
            .args(links)
            .status()
            .expect("run cc");
        assert!(status.success(), "cc failed for {name}");
        library
    }

    #[cfg(unix)]
    #[test]
    fn real_libraries_load_or_say_why_not() {
        let dir = tempfile::tempdir().unwrap();
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        let ok = build(dir.path(), "barsqlok", "return 0;");
        assert_eq!(load(&conn, &[listed(&ok)]).expect("loads"), [], "it adds no functions");

        let renamed = dir.path().join(format!("barsqlok-renamed.{}", std::env::consts::DLL_EXTENSION));
        std::fs::copy(&ok, &renamed).unwrap();
        let renamed = reason(load(&conn, &[listed(&renamed)]));
        assert_eq!(
            renamed,
            "no sqlite3_barsqlokrenamed_init entry point; set the right one or give the file back its original name"
        );

        let failing = build(dir.path(), "barsqlfail", "return 1;");
        let failed = reason(load(&conn, &[listed(&failing)]));
        assert!(failed.starts_with("error during initialization"), "{failed}");

        let sql = conn.query_row("SELECT load_extension(?1)", [ok.display().to_string()], |_| Ok(()));
        assert!(sql.is_err(), "SQL still can't load extensions afterwards");

        let dependency = build(dir.path(), "libbarsqldep", "return 0;");
        let import = "int sqlite3_barsqldep_init(void *, char **, const api_t *);\n";
        let body = "return sqlite3_barsqldep_init(db, err, api);";
        let needs = build_with(dir.path(), "barsqlneeds", import, body, &[&dependency]);
        std::fs::remove_file(&dependency).unwrap();
        let missing = reason(load(&conn, &[listed(&needs)]));
        assert!(missing.contains("libbarsqldep"), "the loader's own, not SQLite's retry with the suffix: {missing}");

        let cut = dir.path().join(format!("barsqlcut.{}", std::env::consts::DLL_EXTENSION));
        let bytes = std::fs::read(&ok).unwrap();
        std::fs::write(&cut, &bytes[..bytes.len() / 2]).unwrap();
        let cut = reason(load(&conn, &[listed(&cut)]));
        assert_ne!(cut, "not a shared library", "past the header check");
        if own_format() == Format::Elf {
            assert_eq!(cut, "the file is incomplete; download or copy it again", "glibc would map it and crash");
        }
    }

    #[cfg(unix)]
    #[test]
    fn an_entry_point_that_isnt_named_after_the_file_can_be_set() {
        let dir = tempfile::tempdir().unwrap();
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        let register = r#"return api->create_function(db, "barsql_compress", 0, 1, 0, barsql_noop, 0, 0);"#;
        let built = build(dir.path(), "compress", register);
        let library = dir.path().join(format!("libsqlitecompress.{}", std::env::consts::DLL_EXTENSION));
        std::fs::copy(&built, &library).unwrap();
        let set = |entry_point: &str| ExtensionFile { entry_point: entry_point.into(), ..listed(&library) };
        let missing =
            "no sqlite3_sqlitecompress_init entry point; set the right one or give the file back its original name";
        let misspelt = "no sqlite3_compres_init entry point; check the spelling";
        for (entry_point, reason) in [("", missing), ("sqlite3_compres_init", misspelt)] {
            let failure = load(&conn, &[set(entry_point)]).unwrap_err().extension.unwrap();
            assert_eq!((failure.reason.as_str(), failure.entry_point), (reason, true));
        }
        let added = load(&conn, &[set("sqlite3_compress_init")]).expect("loads");
        assert_eq!(added, [("barsql_compress".to_string(), "libsqlitecompress".to_string())]);
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_load_runs_the_librarys_initializers_once() {
        let dir = tempfile::tempdir().unwrap();
        let runs = dir.path().join("runs");
        let count = format!(
            "#include <stdio.h>\n__attribute__((constructor)) static void count(void) {{ FILE *f = fopen(\"{}\", \"a\"); \
             if (f) {{ fputc('x', f); fclose(f); }} }}\n",
            runs.display()
        );
        let library = build_with(dir.path(), "barsqlonce", &count, "return 0;", &[]);
        let renamed = dir.path().join(format!("barsqlonce-renamed.{}", std::env::consts::DLL_EXTENSION));
        std::fs::copy(&library, &renamed).unwrap();
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        assert!(reason(load(&conn, &[listed(&renamed)])).starts_with("no "), "SQLite finds no entry point");
        assert_eq!(std::fs::read_to_string(&runs).unwrap(), "x");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn only_a_blocked_download_gets_the_quarantine_hint() {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        use super::with_quarantine_hint;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("downloaded.dylib");
        std::fs::write(&file, b"x").unwrap();
        let blocked = "code signature in <1> not valid for use in process: library load disallowed by system policy";
        assert_eq!(with_quarantine_hint(&file, blocked.into()), blocked, "not downloaded");
        let name = CString::new(file.as_os_str().as_bytes()).unwrap();
        let value = b"0081;00000000;BarSQL;";
        // SAFETY: a valid path, attribute name and value.
        let set = unsafe {
            libc::setxattr(name.as_ptr(), c"com.apple.quarantine".as_ptr(), value.as_ptr().cast(), value.len(), 0, 0)
        };
        assert_eq!(set, 0);
        assert!(with_quarantine_hint(&file, blocked.into()).ends_with("xattr -d com.apple.quarantine clears it"));
        let missing = "Library not loaded: /opt/lib/libgeos_c.1.dylib";
        assert_eq!(with_quarantine_hint(&file, missing.into()), missing, "another cause");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn extension_functions_say_which_extension_they_come_from() {
        use super::super::{SqliteConnectOptions, SqliteEngine};
        let dir = tempfile::tempdir().unwrap();
        let register = r#"return api->create_function(db, "barsql_hello", 0, 1, 0, barsql_noop, 0, 0);"#;
        let library = build(dir.path(), "barsqlfn", register);
        let extensions = vec![listed(&library)];
        let options = SqliteConnectOptions { path: dir.path().join("fn.db"), read_only: false, extensions };
        let engine = SqliteEngine::connect(options).await.expect("connects");
        let functions = engine.list_functions().await.unwrap().functions;
        let find = |name: &str| functions.iter().find(|f| f.name == name).map(|f| (f.builtin, f.source.as_str()));
        assert_eq!(find("barsql_hello"), Some((false, "barsqlfn")));
        assert_eq!(find("abs"), Some((true, "")));
    }
}
