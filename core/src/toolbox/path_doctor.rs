//! Finds PATH entries that point nowhere, repeat an earlier entry or are empty; winget command links whose target
//! was deleted; and which copy of common commands actually runs. It edits only your user PATH, after saving the
//! old value so it can be put back.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use serde::Serialize;
use winreg::RegKey;
use winreg::enums::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, KEY_WRITE};

use super::exports;

const MACHINE_KEY: &str = r"SYSTEM\CurrentControlSet\Control\Session Manager\Environment";

pub const COMMON_COMMANDS: [&str; 18] = ["python", "py", "pip", "node", "npm", "npx", "git", "winget", "code", "ffmpeg", "yt-dlp", "rg", "uv", "cargo", "rustc", "dotnet", "java", "claude"];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum PathScope {
    Machine,
    User,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum PathProblem {
    None,
    Missing,
    Duplicate,
    Empty,
    NotAFolder,
    /// A Python's folder still on PATH after that Python was uninstalled (see python_left_behind).
    LeftBehind,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PathEntry {
    pub scope: PathScope,
    pub index: usize,
    pub raw: String,
    pub expanded: String,
    pub problem: PathProblem,
    pub duplicate_of: Option<String>,
    pub fixable: bool,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CommandHit {
    pub command: String,
    /// In PATH order: the first is the one that runs when you type the command.
    pub locations: Vec<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct BrokenLink {
    pub link: String,
    pub target: String,
}

/// The PATH value exactly as stored, with %VARIABLES% unexpanded.
pub fn raw_path(scope: PathScope) -> String {
    let key = match scope {
        PathScope::User => RegKey::predef(HKEY_CURRENT_USER).open_subkey_with_flags("Environment", KEY_READ),
        PathScope::Machine => RegKey::predef(HKEY_LOCAL_MACHINE).open_subkey_with_flags(MACHINE_KEY, KEY_READ),
    };
    key.and_then(|k| k.get_value::<String, _>("Path")).unwrap_or_default()
}

/// Both PATHs in the order Windows joins them (machine first, then user), each entry judged.
pub fn analyze_system() -> Vec<PathEntry> {
    analyze(&raw_path(PathScope::Machine), &raw_path(PathScope::User), &|d| Path::new(d).is_dir(), &|f| Path::new(f).is_file(), &python_left_behind)
}

/// A folder an uninstalled Python left on PATH: its install folder or its Scripts folder still exists (pip and
/// other packages' files are never removed by the uninstaller), but python.exe is gone, so the pip.exe there fails
/// and, being early in PATH, hides the working pip. Python 3.15's uninstall left both on 6 Dec 2026.
pub fn python_left_behind(dir: &str) -> bool {
    let p = Path::new(dir);
    let in_scripts = p.file_name().is_some_and(|n| n.eq_ignore_ascii_case("Scripts"));
    let Some(root) = (if in_scripts { p.parent() } else { Some(p) }) else { return false };
    let named_python = root.file_name().is_some_and(|n| crate::tools::starts_ic(&n.to_string_lossy(), "python"));
    // A virtual environment keeps python.exe in Scripts and has pyvenv.cfg; that is not a removed install.
    named_python
        && root.join("Lib").is_dir()
        && !root.join("python.exe").is_file()
        && !p.join("python.exe").is_file()
        && !root.join("pyvenv.cfg").is_file()
}

pub fn analyze(machine: &str, user: &str, dir_exists: &dyn Fn(&str) -> bool, file_exists: &dyn Fn(&str) -> bool, left_behind: &dyn Fn(&str) -> bool) -> Vec<PathEntry> {
    let mut list = Vec::new();
    let mut seen: HashMap<String, String> = HashMap::new();
    for (scope, raw) in [(PathScope::Machine, machine), (PathScope::User, user)] {
        let parts: Vec<&str> = raw.split(';').collect();
        for (i, r) in parts.iter().enumerate() {
            let entry = |problem, expanded: String, duplicate_of| PathEntry { scope, index: i, raw: r.to_string(), expanded, problem, duplicate_of, fixable: scope == PathScope::User && problem != PathProblem::None };
            // A trailing ";" is harmless and common; only empty entries in the middle are flagged.
            if r.trim().is_empty() {
                if i < parts.len() - 1 {
                    list.push(entry(PathProblem::Empty, String::new(), None));
                }
                continue;
            }
            let expanded = crate::tools::expand(r.trim().trim_matches('"'));
            let key = normalize(&expanded).to_lowercase();
            let (problem, dup) = match seen.get(&key) {
                Some(first) => (PathProblem::Duplicate, Some(first.clone())),
                None if !dir_exists(&expanded) => (if file_exists(&expanded) { PathProblem::NotAFolder } else { PathProblem::Missing }, None),
                None if left_behind(&expanded) => (PathProblem::LeftBehind, None),
                None => (PathProblem::None, None),
            };
            seen.entry(key).or_insert_with(|| format!("{} PATH entry {}", if scope == PathScope::Machine { "system" } else { "user" }, i + 1));
            list.push(entry(problem, expanded, dup));
        }
    }
    list
}

fn normalize(p: &str) -> String {
    std::path::absolute(p).map(|a| a.to_string_lossy().into_owned()).unwrap_or_else(|_| p.to_string()).trim_end_matches('\\').to_string()
}

/// The PATH for `scope` with the problem entries removed, keeping order and the rest as written.
pub fn cleaned_for(raw: &str, entries: &[PathEntry], scope: PathScope) -> String {
    let drop: HashSet<usize> = entries.iter().filter(|e| e.scope == scope && e.problem != PathProblem::None).map(|e| e.index).collect();
    raw.split(';').enumerate().filter(|(i, p)| !drop.contains(i) && !p.trim().is_empty()).map(|(_, p)| p).collect::<Vec<_>>().join(";")
}

/// The user PATH with the fixable entries removed, keeping order and the rest exactly as written.
pub fn cleaned(user_raw: &str, entries: &[PathEntry]) -> String {
    cleaned_for(user_raw, entries, PathScope::User)
}

fn write_path(scope: PathScope, value: &str) -> Result<(), String> {
    let env = match scope {
        PathScope::User => RegKey::predef(HKEY_CURRENT_USER).open_subkey_with_flags("Environment", KEY_READ | KEY_WRITE),
        PathScope::Machine => RegKey::predef(HKEY_LOCAL_MACHINE).open_subkey_with_flags(MACHINE_KEY, KEY_READ | KEY_WRITE),
    }
    .map_err(|_| "The Environment registry key could not be opened.".to_string())?;
    let expandable = env.get_raw_value("Path").map(|v| v.vtype != winreg::enums::RegType::REG_SZ).unwrap_or(true);
    crate::path_env::write_user_path(&env, value, expandable).map_err(|e| e.to_string())?;
    crate::path_env::broadcast_environment_change();
    Ok(())
}

/// Removes the problem entries from your user PATH. Saves the old value first and returns the backup path.
pub fn fix_user_path(entries: &[PathEntry]) -> Result<String, String> {
    let raw = raw_path(PathScope::User);
    let backup = exports().join(format!("user-path-backup-{}.txt", chrono::Local::now().format("%Y%m%d-%H%M%S")));
    std::fs::write(&backup, &raw).map_err(|e| e.to_string())?;
    write_path(PathScope::User, &cleaned_for(&raw, entries, PathScope::User))?;
    Ok(backup.to_string_lossy().into_owned())
}

/// Removes problem entries from the system PATH (requires admin). Saves a backup first.
pub fn fix_system_path_here(entries: &[PathEntry]) -> Result<String, String> {
    let raw = raw_path(PathScope::Machine);
    let backup = exports().join(format!("system-path-backup-{}.txt", chrono::Local::now().format("%Y%m%d-%H%M%S")));
    std::fs::write(&backup, &raw).map_err(|e| e.to_string())?;
    write_path(PathScope::Machine, &cleaned_for(&raw, entries, PathScope::Machine))?;
    Ok(backup.to_string_lossy().into_owned())
}

pub fn backup_scope(backup_file: &str) -> PathScope {
    let name = Path::new(backup_file).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    if name.starts_with("system-path-backup-") { PathScope::Machine } else { PathScope::User }
}

/// Puts back a user or system PATH saved by fix_user_path or fix_system_path_here.
pub fn restore(backup_file: &str) -> Result<(), String> {
    let text = std::fs::read_to_string(backup_file).map_err(|e| e.to_string())?;
    write_path(backup_scope(backup_file), text.trim())
}

pub fn latest_backup_in(dir: &Path) -> Option<String> {
    let stamp_key = |p: &str| {
        let n = Path::new(p).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let stamp = n.strip_prefix("system-path-backup-").or_else(|| n.strip_prefix("user-path-backup-")).unwrap_or(&n).to_string();
        (stamp, n)
    };
    let mut files: Vec<String> = std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|e| e.path().to_string_lossy().into_owned())
        .filter(|p| {
            let n = Path::new(p).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
            (n.starts_with("user-path-backup-") || n.starts_with("system-path-backup-")) && n.ends_with(".txt")
        })
        .collect();
    files.sort_by_key(|p| stamp_key(p));
    files.pop()
}

pub fn latest_backup() -> Option<String> {
    latest_backup_in(&exports())
}

fn path_exts() -> Vec<String> {
    let pathext = std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into());
    pathext.split(';').filter(|s| !s.is_empty()).map(str::to_lowercase).collect()
}

fn find_command(cmd: &str, dirs: &[&str], exts: &[String]) -> Option<CommandHit> {
    let cmd = cmd.trim();
    if cmd.is_empty() || cmd.contains(['\\', '/', ';']) {
        return None;
    }
    let has_ext = Path::new(cmd).extension().is_some();
    let found: Vec<String> = dirs
        .iter()
        .filter_map(|d| {
            if has_ext {
                let f = Path::new(d).join(cmd);
                f.is_file().then_some(f)
            } else {
                exts.iter().map(|x| Path::new(d).join(format!("{cmd}{x}"))).find(|f| f.is_file())
            }
        })
        .map(|f| f.to_string_lossy().into_owned())
        .collect();
    (!found.is_empty()).then(|| CommandHit { command: cmd.to_string(), locations: found })
}

/// Where each common command is found, in PATH order, so a shadowed python or node shows up.
pub fn commands(entries: &[PathEntry]) -> Vec<CommandHit> {
    let exts = path_exts();
    let dirs: Vec<&str> = entries.iter().filter(|e| e.problem == PathProblem::None).map(|e| e.expanded.as_str()).collect();
    COMMON_COMMANDS.iter().filter_map(|cmd| find_command(cmd, &dirs, &exts)).collect()
}

/// Looks up any command on PATH in search order.
pub fn which(entries: &[PathEntry], command: &str) -> Option<CommandHit> {
    let exts = path_exts();
    let dirs: Vec<&str> = entries.iter().filter(|e| e.problem == PathProblem::None).map(|e| e.expanded.as_str()).collect();
    find_command(command, &dirs, &exts)
}

/// Command links in WinGet\Links whose target file was deleted (the yt-dlp FFmpeg case of 3 Nov 2026).
pub fn broken_winget_links() -> Vec<BrokenLink> {
    let links = crate::updater::path_health::links_dir();
    let Ok(rd) = std::fs::read_dir(&links) else { return Vec::new() };
    rd.flatten()
        .filter_map(|e| {
            let target = std::fs::read_link(e.path()).ok()?;
            let full = if target.is_absolute() { target } else { links.join(target) };
            (!full.exists()).then(|| BrokenLink { link: e.path().to_string_lossy().into_owned(), target: full.to_string_lossy().into_owned() })
        })
        .collect()
}

/// Plain `python` runs one Python while your packages live in another.
#[derive(Clone, Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PythonMismatch {
    pub runs: String,
    pub runs_version: String,
    pub runs_packages: usize,
    pub main: String,
    pub main_version: String,
    pub main_packages: usize,
}

/// Some when plain `python` is not the Python your packages live in (the empty Python 3.15 of 4 Nov 2026).
pub fn python_mismatch() -> Option<PythonMismatch> {
    mismatch_of(&crate::tools::pythons(), &crate::tools::python_on_path()?)
}

pub fn mismatch_of(all: &[crate::tools::PythonInstall], on_path: &str) -> Option<PythonMismatch> {
    let main = crate::tools::main_python(all)?;
    if main.exe.eq_ignore_ascii_case(on_path) {
        return None;
    }
    let runs = all.iter().find(|p| p.exe.eq_ignore_ascii_case(on_path));
    Some(PythonMismatch {
        runs: on_path.to_string(),
        runs_version: runs.map(|r| r.version.clone()).unwrap_or_default(),
        runs_packages: runs.map_or(0, |r| r.packages),
        main: main.exe.clone(),
        main_version: main.version.clone(),
        main_packages: main.packages,
    })
}

/// Whether a path is the Windows Store "python" alias, which opens the Store instead of running Python.
pub fn is_store_alias(path: &str) -> bool {
    crate::tools::contains_ic(path, r"\Microsoft\WindowsApps\")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(machine: &str, user: &str) -> Vec<PathEntry> {
        let dirs = [r"C:\Windows", r"C:\Tools", r"C:\Users\x\bin"];
        analyze(machine, user, &|d| dirs.iter().any(|x| x.eq_ignore_ascii_case(d.trim_end_matches('\\'))), &|f| f.to_lowercase().ends_with(".exe"), &|_| false)
    }

    #[test]
    fn finds_folders_an_uninstalled_python_left_on_path() {
        let tmp = std::env::temp_dir().join(format!("st-leftpy-{}", std::process::id()));
        // What Python 3.15's uninstall left: Lib and Scripts\pip.exe, no python.exe.
        let gone = tmp.join("Python315");
        std::fs::create_dir_all(gone.join(r"Lib\site-packages")).unwrap();
        std::fs::create_dir_all(gone.join("Scripts")).unwrap();
        std::fs::write(gone.join(r"Scripts\pip.exe"), b"x").unwrap();
        // A working install and a virtual environment are fine.
        let live = tmp.join("Python314");
        std::fs::create_dir_all(live.join("Lib")).unwrap();
        std::fs::create_dir_all(live.join("Scripts")).unwrap();
        std::fs::write(live.join("python.exe"), b"x").unwrap();
        let venv = tmp.join("python-env");
        std::fs::create_dir_all(venv.join("Lib")).unwrap();
        std::fs::create_dir_all(venv.join("Scripts")).unwrap();
        std::fs::write(venv.join(r"Scripts\python.exe"), b"x").unwrap();
        std::fs::write(venv.join("pyvenv.cfg"), b"home = x").unwrap();
        let s = |p: &Path| p.to_string_lossy().into_owned();
        assert!(python_left_behind(&s(&gone)));
        assert!(python_left_behind(&s(&gone.join("Scripts"))));
        assert!(!python_left_behind(&s(&live)));
        assert!(!python_left_behind(&s(&live.join("Scripts"))));
        assert!(!python_left_behind(&s(&venv.join("Scripts"))));
        assert!(!python_left_behind(r"C:\Windows"));
        // Judged as a problem, and so removed by Fix system PATH like a missing folder.
        let machine = format!("{};{};{}", s(&gone.join("Scripts")), s(&gone), s(&live));
        let e = analyze(&machine, "", &|d| Path::new(d).is_dir(), &|f| Path::new(f).is_file(), &python_left_behind);
        assert_eq!(e.iter().filter(|x| x.problem == PathProblem::LeftBehind).count(), 2);
        assert_eq!(cleaned_for(&machine, &e, PathScope::Machine), s(&live));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn notices_when_plain_python_is_not_where_the_packages_are() {
        let p = |exe: &str, v: &str, n| crate::tools::PythonInstall { exe: exe.into(), version: v.into(), packages: n };
        let all = [p(r"C:\Python315\python.exe", "3.15", 2), p(r"C:\Python314\python.exe", "3.14", 104)];
        let m = mismatch_of(&all, r"C:\Python315\python.exe").unwrap();
        assert_eq!((m.runs_version.as_str(), m.runs_packages, m.main_version.as_str(), m.main_packages), ("3.15", 2, "3.14", 104));
        assert!(mismatch_of(&all, r"c:\python314\PYTHON.EXE").is_none());
    }

    #[test]
    fn finds_missing_duplicate_empty_and_file_entries() {
        let e = run(r"C:\Windows;C:\Tools", r"C:\Users\x\bin;C:\Gone;C:\tools\;;C:\Tools\app.exe;");
        let by = |raw: &str| e.iter().find(|x| x.raw == raw).unwrap();
        assert_eq!(by(r"C:\Gone").problem, PathProblem::Missing);
        assert_eq!((by(r"C:\tools\").problem, by(r"C:\tools\").duplicate_of.as_deref()), (PathProblem::Duplicate, Some("system PATH entry 2")));
        assert_eq!(e.iter().filter(|x| x.problem == PathProblem::Empty).count(), 1);
        assert_eq!(by(r"C:\Tools\app.exe").problem, PathProblem::NotAFolder);
        assert_eq!(e.iter().filter(|x| x.fixable).count(), 4);
        assert!(e.iter().filter(|x| x.scope == PathScope::Machine).all(|x| !x.fixable));
        assert!(run("", r"C:\Tools;").iter().all(|x| x.problem == PathProblem::None));
    }

    #[test]
    fn cleaning_keeps_good_entries_as_written() {
        let e = |i, raw: &str, p| PathEntry { scope: PathScope::User, index: i, raw: raw.into(), expanded: raw.into(), problem: p, duplicate_of: None, fixable: true };
        let entries = [e(1, r"C:\Gone", PathProblem::Missing), e(2, r"C:\Users\x\bin", PathProblem::Duplicate), e(3, "", PathProblem::Empty)];
        assert_eq!(cleaned(r"%USERPROFILE%\bin;C:\Gone;C:\Users\x\bin;;C:\tools", &entries), r"%USERPROFILE%\bin;C:\tools");
        assert!(is_store_alias(r"C:\Users\x\AppData\Local\Microsoft\WindowsApps\python.exe"));
    }

    #[test]
    fn find_command_ignores_paths_and_blank() {
        let exts = vec![".exe".to_string()];
        assert!(find_command("", &[r"C:\Windows"], &exts).is_none());
        assert!(find_command(r"C:\Windows\cmd.exe", &[r"C:\Windows"], &exts).is_none());
    }

    #[test]
    fn latest_backup_picks_newest_across_user_and_system() {
        let dir = std::env::temp_dir().join(format!("st-pathbak-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("user-path-backup-20261112-144309.txt"), "u1").unwrap();
        std::fs::write(dir.join("system-path-backup-20261127-001546.txt"), "m1").unwrap();
        std::fs::write(dir.join("user-path-backup-20261126-100000.txt.restored"), "old").unwrap();
        let best = latest_backup_in(&dir).unwrap();
        assert!(best.ends_with("system-path-backup-20261127-001546.txt"));
        assert_eq!(backup_scope(&best), PathScope::Machine);
        std::fs::write(dir.join("user-path-backup-20261208-120000.txt"), "u2").unwrap();
        let best2 = latest_backup_in(&dir).unwrap();
        assert!(best2.ends_with("user-path-backup-20261208-120000.txt"));
        assert_eq!(backup_scope(&best2), PathScope::User);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
