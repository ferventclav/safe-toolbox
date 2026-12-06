//! Finds the command-line tools the checks need, using the PATH as it is in the registry right now,
//! and the folders Windows keeps for this user.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use regex::Regex;
use winreg::RegKey;
use winreg::enums::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};

pub fn env(name: &str) -> String {
    std::env::var(name).unwrap_or_default()
}

pub fn home() -> PathBuf {
    PathBuf::from(env("USERPROFILE"))
}

pub fn local_app_data() -> PathBuf {
    PathBuf::from(env("LOCALAPPDATA"))
}

pub fn app_data() -> PathBuf {
    PathBuf::from(env("APPDATA"))
}

pub fn program_data() -> PathBuf {
    let p = env("ProgramData");
    PathBuf::from(if p.is_empty() { r"C:\ProgramData".to_string() } else { p })
}

pub fn program_files() -> PathBuf {
    let p = env("ProgramFiles");
    PathBuf::from(if p.is_empty() { r"C:\Program Files".to_string() } else { p })
}

pub fn windows_dir() -> PathBuf {
    let p = env("SystemRoot");
    PathBuf::from(if p.is_empty() { r"C:\Windows".to_string() } else { p })
}

pub fn system_dir() -> PathBuf {
    windows_dir().join("System32")
}

/// "C:" for the drive Windows runs from.
pub fn system_drive() -> String {
    let d = env("SystemDrive");
    if d.is_empty() { "C:".into() } else { d }
}

pub fn powershell() -> String {
    system_dir().join("WindowsPowerShell").join("v1.0").join("powershell.exe").to_string_lossy().into_owned()
}

/// %VAR% references expanded the way Windows does.
pub fn expand(s: &str) -> String {
    use windows::Win32::System::Environment::ExpandEnvironmentStringsW;
    use windows::core::HSTRING;
    if !s.contains('%') {
        return s.to_string();
    }
    let src = HSTRING::from(s);
    unsafe {
        let n = ExpandEnvironmentStringsW(&src, None);
        if n == 0 {
            return s.to_string();
        }
        let mut buf = vec![0u16; n as usize];
        let n = ExpandEnvironmentStringsW(&src, Some(&mut buf));
        if n == 0 {
            return s.to_string();
        }
        String::from_utf16_lossy(&buf[..(n as usize).saturating_sub(1)])
    }
}

/// The raw (unexpanded) PATH value of HKCU\Environment or the machine environment key.
pub fn registry_path(machine: bool) -> String {
    let (root, key) = if machine {
        (RegKey::predef(HKEY_LOCAL_MACHINE), r"SYSTEM\CurrentControlSet\Control\Session Manager\Environment")
    } else {
        (RegKey::predef(HKEY_CURRENT_USER), "Environment")
    };
    root.open_subkey(key).and_then(|k| k.get_value::<String, _>("Path")).unwrap_or_default()
}

/// Machine PATH, then user PATH, then anything only this process had (WindowsApps aliases).
pub fn fresh_path() -> String {
    let mut seen = HashSet::new();
    let mut parts = Vec::new();
    for block in [registry_path(true), registry_path(false), env("Path")] {
        for raw in block.split(';').filter(|s| !s.trim().is_empty()) {
            let dir = expand(raw.trim());
            if !dir.is_empty() && seen.insert(dir.trim_end_matches('\\').to_lowercase()) {
                parts.push(dir);
            }
        }
    }
    parts.join(";")
}

pub fn find(exe: &str, skip_windows_apps: bool) -> Option<String> {
    for dir in fresh_path().split(';') {
        if skip_windows_apps && dir.to_lowercase().contains("windowsapps") {
            continue;
        }
        let candidate = Path::new(dir).join(exe);
        if candidate.is_file() {
            return Some(candidate.to_string_lossy().into_owned());
        }
    }
    None
}

fn existing(p: PathBuf) -> Option<String> {
    p.is_file().then(|| p.to_string_lossy().into_owned())
}

pub fn winget() -> String {
    find("winget.exe", false)
        .unwrap_or_else(|| local_app_data().join(r"Microsoft\WindowsApps\winget.exe").to_string_lossy().into_owned())
}

/// winget ships with App Installer; some PCs (LTSC, Server, stripped images) don't have it.
pub fn has_winget() -> bool {
    Path::new(&winget()).exists()
}

pub fn npm() -> Option<String> {
    find("npm.cmd", false)
}

pub fn rustup() -> Option<String> {
    find("rustup.exe", false).or_else(|| existing(home().join(r".cargo\bin\rustup.exe")))
}

pub fn claude() -> Option<String> {
    find("claude.exe", false).or_else(|| find("claude.cmd", false)).or_else(|| existing(home().join(r".local\bin\claude.exe")))
}

pub fn chocolatey_root() -> PathBuf {
    let v = env("ChocolateyInstall");
    if v.is_empty() { program_data().join("chocolatey") } else { PathBuf::from(v) }
}

pub fn choco() -> Option<String> {
    find("choco.exe", false).or_else(|| existing(chocolatey_root().join(r"bin\choco.exe")))
}

pub fn scoop() -> Option<String> {
    let root = { let s = env("SCOOP"); if s.is_empty() { home().join("scoop") } else { PathBuf::from(s) } };
    find("scoop.cmd", false).or_else(|| existing(root.join(r"shims\scoop.cmd")))
}

/// True when a file can be created in the folder as the current user (ACLs, not just the read-only flag).
pub fn can_write(dir: &Path) -> bool {
    let probe = dir.join(format!(".safeupdater-{}", std::process::id()));
    match std::fs::OpenOptions::new().write(true).create_new(true).open(&probe) {
        Ok(f) => {
            drop(f);
            let _ = std::fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

/// One Python installation: never a virtual environment and never the Microsoft Store stub.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PythonInstall {
    pub exe: String,
    /// "3.14", or empty when it can't be told.
    pub version: String,
    /// Packages installed for it: its own site-packages plus this user's site-packages for that version.
    pub packages: usize,
}

/// "3.14" from an install folder name ("Python314", "Python313-32") or its DLL ("python314.dll").
pub fn python_version_from_name(name: &str) -> Option<String> {
    static RE: std::sync::LazyLock<Regex> =
        std::sync::LazyLock::new(|| Regex::new(r"(?i)^python(\d)(\d+)(?:-32|-arm64)?(?:\.dll)?$").unwrap());
    let c = RE.captures(name)?;
    Some(format!("{}.{}", &c[1], &c[2]))
}

fn python_version_of(exe: &Path) -> Option<String> {
    let dir = exe.parent()?;
    if let Some(v) = dir.file_name().and_then(|n| python_version_from_name(&n.to_string_lossy())) {
        return Some(v);
    }
    std::fs::read_dir(dir).ok()?.flatten().find_map(|e| python_version_from_name(&e.file_name().to_string_lossy()))
}

/// A virtual environment's python.exe: pyvenv.cfg sits beside it or one folder up (Scripts\python.exe).
fn is_venv_python(exe: &Path) -> bool {
    exe.ancestors().skip(1).take(2).any(|d| d.join("pyvenv.cfg").is_file())
}

fn count_dist_info(dir: &Path) -> usize {
    std::fs::read_dir(dir)
        .map(|rd| rd.flatten().filter(|e| e.path().is_dir() && ends_ic(&e.file_name().to_string_lossy(), ".dist-info")).count())
        .unwrap_or(0)
}

/// python.exe paths registered under PEP 514 (python.org and Chocolatey installers write these).
fn registered_pythons() -> Vec<PathBuf> {
    let mut out = Vec::new();
    for (root, key) in [
        (HKEY_LOCAL_MACHINE, r"SOFTWARE\Python\PythonCore"),
        (HKEY_CURRENT_USER, r"SOFTWARE\Python\PythonCore"),
        (HKEY_LOCAL_MACHINE, r"SOFTWARE\WOW6432Node\Python\PythonCore"),
    ] {
        let Ok(core) = RegKey::predef(root).open_subkey(key) else { continue };
        for tag in core.enum_keys().flatten() {
            let Ok(ip) = core.open_subkey(format!(r"{tag}\InstallPath")) else { continue };
            let exe = ip
                .get_value::<String, _>("ExecutablePath")
                .ok()
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
                .or_else(|| ip.get_value::<String, _>("").ok().filter(|s| !s.is_empty()).map(|d| Path::new(&d).join("python.exe")));
            out.extend(exe);
        }
    }
    out
}

/// Every Python on this PC, each once: what plain `python` runs first, then the folders the python.org and
/// Chocolatey installers use, then the PEP 514 registry entries.
pub fn pythons() -> Vec<PythonInstall> {
    let mut exes: Vec<PathBuf> = Vec::new();
    exes.extend(find("python.exe", true).map(PathBuf::from));
    for parent in [PathBuf::from(format!("{}\\", system_drive())), local_app_data().join(r"Programs\Python")] {
        if let Ok(rd) = std::fs::read_dir(&parent) {
            let mut dirs: Vec<PathBuf> =
                rd.flatten().map(|e| e.path()).filter(|p| p.is_dir() && p.file_name().is_some_and(|n| starts_ic(&n.to_string_lossy(), "python3"))).collect();
            dirs.sort();
            exes.extend(dirs.into_iter().map(|d| d.join("python.exe")));
        }
    }
    exes.extend(registered_pythons());
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for exe in exes {
        if !exe.is_file() || is_venv_python(&exe) || !seen.insert(fold(&exe.to_string_lossy())) {
            continue;
        }
        let version = python_version_of(&exe).unwrap_or_default();
        let own = exe.parent().map(|d| count_dist_info(&d.join(r"Lib\site-packages"))).unwrap_or(0);
        let user = if version.is_empty() {
            0
        } else {
            count_dist_info(&app_data().join(format!(r"Python\Python{}\site-packages", version.replace('.', ""))))
        };
        out.push(PythonInstall { exe: exe.to_string_lossy().into_owned(), version, packages: own + user });
    }
    out
}

/// The Python your packages live in: of every install, the one with the most packages; on a tie, the one plain
/// `python` runs. Plain `python` alone is not enough: Chocolatey installed Python 3.15 beside 3.14 on 4 Nov 2026
/// and put it first on PATH, while every package stayed with 3.14, so checks looked at an empty Python.
pub fn main_python(list: &[PythonInstall]) -> Option<&PythonInstall> {
    let most = list.iter().map(|p| p.packages).max()?;
    list.iter().find(|p| p.packages == most)
}

/// python.exe of the main Python (see main_python).
pub fn python() -> Option<String> {
    main_python(&pythons()).map(|p| p.exe.clone())
}

/// What plain `python` runs, skipping the Microsoft Store stub.
pub fn python_on_path() -> Option<String> {
    find("python.exe", true)
}

/// Lower-case, for comparing paths and ids the way Windows does.
pub fn fold(s: &str) -> String {
    s.to_lowercase()
}

pub fn eq_ic(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

pub fn contains_ic(hay: &str, needle: &str) -> bool {
    hay.to_lowercase().contains(&needle.to_lowercase())
}

pub fn starts_ic(hay: &str, prefix: &str) -> bool {
    hay.to_lowercase().starts_with(&prefix.to_lowercase())
}

pub fn ends_ic(hay: &str, suffix: &str) -> bool {
    hay.to_lowercase().ends_with(&suffix.to_lowercase())
}

/// True when running as an administrator (elevated token).
pub fn is_elevated() -> bool {
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation};
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return false;
        }
        let mut elevation = TOKEN_ELEVATION::default();
        let mut len = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            Some(&mut elevation as *mut _ as *mut _),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut len,
        )
        .is_ok();
        let _ = CloseHandle(token);
        ok && elevation.TokenIsElevated != 0
    }
}

/// The SID of the account this process runs as, as "S-1-5-21-...".
pub fn current_user_sid() -> Option<String> {
    use windows::Win32::Foundation::{CloseHandle, HANDLE, HLOCAL, LocalFree};
    use windows::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows::Win32::Security::{GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser};
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    use windows::core::PWSTR;
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).ok()?;
        let mut len = 0u32;
        let _ = GetTokenInformation(token, TokenUser, None, 0, &mut len);
        let mut buf = vec![0u8; len as usize];
        let ok = GetTokenInformation(token, TokenUser, Some(buf.as_mut_ptr() as *mut _), len, &mut len).is_ok();
        let _ = CloseHandle(token);
        if !ok {
            return None;
        }
        let user = &*(buf.as_ptr() as *const TOKEN_USER);
        let mut s = PWSTR::null();
        ConvertSidToStringSidW(user.User.Sid, &mut s).ok()?;
        let out = s.to_string().ok();
        let _ = LocalFree(Some(HLOCAL(s.0 as *mut _)));
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn py(exe: &str, version: &str, packages: usize) -> PythonInstall {
        PythonInstall { exe: exe.into(), version: version.into(), packages }
    }

    #[test]
    fn python_versions_from_folder_and_dll_names() {
        assert_eq!(python_version_from_name("Python314").as_deref(), Some("3.14"));
        assert_eq!(python_version_from_name("python315.dll").as_deref(), Some("3.15"));
        assert_eq!(python_version_from_name("Python313-32").as_deref(), Some("3.13"));
        assert_eq!(python_version_from_name("python3.dll"), None);
        assert_eq!(python_version_from_name("Python314-backup"), None);
    }

    #[test]
    fn main_python_is_where_the_packages_are() {
        // 6 Dec 2026: plain python ran an empty 3.15 while 104 packages sat in 3.14.
        let list = [py(r"C:\Python315\python.exe", "3.15", 2), py(r"C:\Python314\python.exe", "3.14", 104)];
        assert_eq!(main_python(&list).unwrap().version, "3.14");
        // On a tie the first in the list wins, and the list starts with what plain python runs.
        let tie = [py(r"C:\A\python.exe", "3.13", 5), py(r"C:\B\python.exe", "3.14", 5)];
        assert_eq!(main_python(&tie).unwrap().exe, r"C:\A\python.exe");
        assert!(main_python(&[]).is_none());
    }

    #[test]
    fn venv_pythons_are_not_installs() {
        let tmp = std::env::temp_dir().join(format!("st-venv-{}", std::process::id()));
        let scripts = tmp.join("Scripts");
        std::fs::create_dir_all(&scripts).unwrap();
        std::fs::write(tmp.join("pyvenv.cfg"), r"home = C:\Python314").unwrap();
        assert!(is_venv_python(&scripts.join("python.exe")));
        assert!(!is_venv_python(Path::new(r"C:\Python314\python.exe")));
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
