# Safe Toolbox

Safe Updater and Safe Disk Cleaner in one Windows app, plus the maintenance tools a developer's laptop needs
now and then: health checks, repairs, a PATH doctor, a big-files view and an app-list backup.

It is one file, `Safe Toolbox.exe`, with no installer and no files beside it.

## What each page does

| Page | What it does | Changes anything? |
| --- | --- | --- |
| Home | One card per tool: safe updates waiting, space to free, health warnings, background checks, recent runs. | No |
| Updates | winget apps, Chocolatey, Scoop, pip (for every Python that has packages, not only the one plain `python` runs), npm, Rust and Claude Code, checked together. Updates that could break something are left out, and the list says why. A new Python feature version (3.14 to 3.15) is never picked for you: installers put it beside the old one, it takes over plain `python`, and your packages stay behind. Microsoft Edge is left out because it updates itself. You can skip one version or hide an update for good. Windows updates, drivers and the NVIDIA driver are listed too, but Windows Update and the NVIDIA app install them: the page opens those for you. | Only what you tick, after you press Update |
| Clean up | Everything Windows Disk Cleanup covers, plus app and browser caches it never sees. Every path goes through the guard first (below). | Only the rows you tick |
| Big files | The largest files in your profile, with a tag for models, videos, archives and installers. | Only a file you choose, and it goes to the Recycle Bin |
| Health | Blue screens with their stop codes, unexpected shutdowns, app crashes, drive health and wear, battery wear and the antivirus Windows Security reports. All read from what Windows already records. A button makes a restore point. | Only if you make a restore point |
| Repair | DISM then SFC, chkdsk /scan, DNS flush, network reset, Windows Update reset, winget source repair, Explorer restart, Store cache reset. Each one is a documented Windows command and you see its output. | Yes, the one you run |
| PATH doctor | Dead and repeated PATH entries, folders an uninstalled Python left behind (their pip no longer works), which copy of python, node or git runs, a plain `python` that isn't the Python your packages are in, and winget command links an update broke. | Your user PATH, or the system PATH after asking for admin; a backup is saved first |
| App list | Saves winget apps (as the file `winget import` reads), pip user packages, global npm packages and VS Code extensions to Documents\Safe Toolbox\App lists. Restores apps through winget import in a window you can watch. | Restoring installs apps |
| History | Every update run and every clean, from the logs both tools keep. | No |
| Settings | Theme, accent colour, backdrop, background checks, update and cleanup options. | Settings only |

## What it never does

- Install or delete anything in the background. Background checks only look and notify you.
- Clean the registry. Microsoft does not support registry cleaners (KB 2563254).
- Change Windows services, privacy settings or telemetry.
- Touch documents, pictures, videos, game saves, AI models, `.ssh`, installed tools or synced folders
  without you picking that exact file.
- Run as admin on its own. The window always runs as you. The parts that need admin (Chocolatey and
  machine-wide app updates, the Windows cleanup rows, repairs, drive wear) start a separate helper and
  Windows asks you each time.
- Install Windows updates or drivers. Windows Update does that.

## The cleaner's guard

Every path is checked before anything is deleted. A path is refused when it is outside the allowed roots,
inside or containing a protected folder, reached through a junction, holding a PATH entry, a registered
install location or a winget link target, or listed in `%APPDATA%\SafeDiskCleaner\protect.txt`. An open
app's cache is skipped and the row says which app to close. The reasoning for each rule is in
[docs/CLEANER-DECISIONS.md](docs/CLEANER-DECISIONS.md).

## Accent colour

Safe Toolbox follows the Windows switch "Show accent colour on title bars and window borders": when it is
off, buttons, ticks and switches use neutral greys. Settings can also force the accent on or off.

## The window

The logic is Rust. The window is a WebView2 page built from the Fluent Desktop components (licence in
`app/ui/NOTICE.txt`), with Mica or Mica Alt behind it and Segoe Fluent Icons from Windows. WebView2 ships
with Windows 11, so nothing else is installed. Nothing is unpacked on launch.

## Where it keeps things

| What | Where |
| --- | --- |
| Toolbox settings, background check result, error log | `%LOCALAPPDATA%\SafeToolbox` |
| Update settings, hidden and skipped updates, run logs, pip snapshots | `%LOCALAPPDATA%\SafeUpdater` |
| Folders you protected from cleaning | `%APPDATA%\SafeDiskCleaner\protect.txt` |
| Cleanup run log | `%LOCALAPPDATA%\SafeDiskCleaner` |
| Saved app lists | `Documents\Safe Toolbox\App lists` |

The update and cleaner folders are the ones the separate apps used, so nothing from them is lost.

## Background checks

Off by default. When you turn one on in Settings, a Task Scheduler task named "Safe Toolbox background
check" runs the exe with `--background`, as you and never as admin, daily or weekly around 12:30 (or at the
next chance if the PC was off). It notifies you when safe updates are ready or there is a lot to clean.
Turning both checks off removes the task.

## Command line

```
"Safe Toolbox.exe"                  the window
"Safe Toolbox.exe" --check --json   the background check once, printed as JSON, for scripts and agents
                                    (leftOutItems says what was held back and why)
"Safe Toolbox.exe" --open safe-toolbox:updates   the window on one page (what a notification click runs)
```

The exe also runs as its own elevated helpers (`--worker`, `--clean-worker`, `--repair`, `--admin-task`).
Those are started by the app, not by hand.

## Build

Needs Rust (stable) on Windows.

```
cargo test -p toolbox-core
cargo build --release -p safe-toolbox
```

The output is `target/release/safe-toolbox.exe`, one file. It can be renamed.

## Layout

```
core/src/updater    update sources, safety rules, the elevated update worker
core/src/cleaner    cleanup rules, the guard, the elevated cleanup worker
core/src/toolbox    settings, health, repairs, PATH doctor, big files, app list, history, schedule, notifications
app/src             the Tauri window, its commands and the command-line modes
app/ui              the pages (HTML, CSS, JS) and the Fluent Desktop kit
```

## Licence

MIT. See [LICENSE](LICENSE).
