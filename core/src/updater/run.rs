//! One "Update selected" press. Admin items go to the elevated helper in one batch (one UAC prompt); the
//! user-level tools (Scoop, npm, pip, rustup, claude) run here as the user, so their files stay the user's.
//! The two lanes run at the same time; a tool waits for the helper only when the helper updates what it needs.

use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::dev::{PythonSource, normalize};
use super::model::{ItemStatus, RunSummary, UpdateItem, UpdateSource};
use super::sources::ScoopSource;
use super::storage::{self, Settings, append};
use super::winget::{self, WingetOutcome};
use super::worker::{self, JobItem, ProgressReader, WorkerJob};
use super::{path_health, smoke};
use crate::proc::{self, ProcResult, minutes};
use crate::time;
use crate::tools::{self, contains_ic};

/// "Stop after this update": the installer that is running finishes (stopping one halfway can break the app),
/// and nothing new starts, here or in the admin helper.
#[derive(Clone, Default)]
pub struct StopHandle {
    flag: Arc<AtomicBool>,
    file: Arc<Mutex<Option<PathBuf>>>,
}

impl StopHandle {
    pub fn request(&self) {
        self.flag.store(true, Ordering::SeqCst);
        if let Some(f) = self.file.lock().unwrap().as_ref() {
            let _ = std::fs::write(f, "stop");
        }
    }
    pub fn requested(&self) -> bool {
        self.flag.load(Ordering::SeqCst)
    }
}

pub type Changed<'a> = &'a (dyn Fn(&UpdateItem) + Sync);
pub type Status<'a> = &'a (dyn Fn(&str) + Sync);

pub struct UpdateRun<'a> {
    pub settings: Settings,
    pub stop: StopHandle,
    changed: Changed<'a>,
    status: Status<'a>,
    summary: RunSummary,
    /// The latest status of each lane (admin helper, as-you tools); the window shows both on one line.
    lanes: Mutex<[String; 2]>,
}

const ADMIN: usize = 0;
const USER: usize = 1;

/// The as-you tools that wait for the admin batch instead of running beside it: one whose runtime the batch
/// updates (npm and Claude Code while Node.js installs, pip while Python does, rustup while Rust does, Scoop
/// while Git does), and Python while its before-and-after test is on, because an app updating mid-test (Office,
/// a PDF tool) would look like the Python update broke it.
pub fn wait_for_admin(admin: &[UpdateItem], test_after_update: bool) -> HashSet<UpdateSource> {
    let mut w = HashSet::new();
    if admin.is_empty() {
        return w;
    }
    if test_after_update {
        w.insert(UpdateSource::Python);
    }
    for i in admin {
        let id = i.id.to_lowercase();
        if id.starts_with("openjs.nodejs") || id.starts_with("nodejs") {
            w.extend([UpdateSource::Node, UpdateSource::ClaudeCode]);
        }
        if id.starts_with("python") {
            w.insert(UpdateSource::Python);
        }
        if id.starts_with("rustlang.") || id.starts_with("rustup") || id == "rust" || id.starts_with("rust-") {
            w.insert(UpdateSource::Rust);
        }
        if id.starts_with("anthropic.claudecode") || id == "claude-code" {
            w.insert(UpdateSource::ClaudeCode);
        }
        if matches!(id.as_str(), "git.git" | "git" | "git.install") {
            w.insert(UpdateSource::Scoop);
        }
    }
    w
}

fn pip_install(scope: Option<&str>, upgrade: bool) -> Vec<String> {
    let mut a: Vec<String> = ["-m", "pip", "install", "--disable-pip-version-check", "--no-warn-script-location"].map(String::from).to_vec();
    if scope == Some("user") {
        a.push("--user".into());
    }
    if upgrade {
        a.push("--upgrade".into());
    }
    a
}

fn keep(item: &mut UpdateItem, r: &ProcResult) {
    item.output = r.tail(12);
}

impl<'a> UpdateRun<'a> {
    pub fn new(settings: Settings, stop: StopHandle, changed: Changed<'a>, status: Status<'a>) -> Self {
        UpdateRun { settings, stop, changed, status, summary: RunSummary::default(), lanes: Mutex::default() }
    }

    /// Sets one lane's status and shows both lanes' latest on one line.
    fn say(&self, lane: usize, text: &str) {
        let mut l = self.lanes.lock().unwrap();
        l[lane] = text.to_string();
        let line: Vec<&str> = l.iter().map(String::as_str).filter(|s| !s.is_empty()).collect();
        (self.status)(&line.join(" · "));
    }

    fn set(&self, item: &mut UpdateItem, status: ItemStatus, message: Option<&str>) {
        item.status = status;
        if let Some(m) = message {
            item.result = Some(m.to_string());
        }
        (self.changed)(item);
    }

    /// True (and the item marked as kept back) when a stop was asked for before it started.
    fn stopped(&self, item: &mut UpdateItem) -> bool {
        if !self.stop.requested() {
            return false;
        }
        self.set(item, ItemStatus::Skipped, Some("Stopped before it started"));
        true
    }

    fn log(&self, text: &str) {
        append(std::path::Path::new(&self.summary.log_file), text);
    }

    /// A heading, the output and the exit code in one write, so the admin helper writing to the same log at
    /// the same time can't land between them.
    fn log_block(&self, heading: &str, r: &ProcResult) {
        self.log(&format!("{heading}\n{}exit {}", r.output, r.exit_code));
    }

    pub fn run(&mut self, requested: Vec<UpdateItem>) -> (Vec<UpdateItem>, RunSummary) {
        // Hidden items are unsafe by policy; never act on one, whatever the caller passed. One item per key.
        let mut seen = HashSet::new();
        let mut items: Vec<UpdateItem> = requested.into_iter().filter(|i| i.selectable && !i.hidden && seen.insert(i.key())).collect();
        let stamp = time::now().format("%Y%m%d-%H%M%S").to_string();
        self.summary = RunSummary { log_file: storage::new_run_log(&stamp).to_string_lossy().into_owned(), ..Default::default() };
        *self.stop.file.lock().unwrap() = Some(storage::jobs().join(format!("stop-{stamp}.flag")));
        if self.stop.requested() {
            self.stop.request();
        }
        self.log(&format!("Safe Toolbox update run {}, {} items", time::now().format("%Y-%m-%d %H:%M"), items.len()));
        for i in items.iter_mut() {
            i.result = None;
            i.output.clear();
            i.retry_locally = false;
            i.reboot_needed = false;
            self.set(i, ItemStatus::Queued, Some("Waiting"));
        }

        let order: Vec<String> = items.iter().map(UpdateItem::key).collect();
        let (mut admin, mut user): (Vec<UpdateItem>, Vec<UpdateItem>) = items.into_iter().partition(|i| i.needs_admin);
        let waits = wait_for_admin(&admin, self.settings.test_after_update);
        let restore_point = self.settings.restore_point;
        let mut settings = std::mem::take(&mut self.settings);
        let mut admin_notes = Vec::new();
        let mut user_notes = Vec::new();
        {
            let this = &*self;
            std::thread::scope(|s| {
                let lane = (!admin.is_empty()).then(|| s.spawn(|| this.admin_lane(&mut admin, &stamp, restore_point)));
                this.user_lane(&mut user, &|src| !waits.contains(&src), &mut settings, &mut user_notes, &stamp);
                if let Some(h) = lane {
                    if user.iter().any(|i| waits.contains(&i.source) && i.status == ItemStatus::Queued) {
                        this.say(USER, "The rest waits for the app installs to finish");
                    }
                    admin_notes = h.join().unwrap_or_default();
                }
                this.user_lane(&mut user, &|src| waits.contains(&src), &mut settings, &mut user_notes, &stamp);
            });
        }
        self.settings = settings;
        self.summary.notes.extend(admin_notes);
        self.summary.notes.extend(user_notes);
        if let Some(f) = self.stop.file.lock().unwrap().take() {
            let _ = std::fs::remove_file(f);
        }
        let mut items: Vec<UpdateItem> = admin.into_iter().chain(user).collect();
        items.sort_by_key(|i| order.iter().position(|k| *k == i.key()));

        let now = time::now();
        for i in items.iter_mut() {
            if i.status == ItemStatus::Queued && self.stop.requested() {
                self.set(i, ItemStatus::Skipped, Some("Stopped before it started"));
            }
            if matches!(i.status, ItemStatus::Queued | ItemStatus::Running) {
                let msg = i.result.clone().unwrap_or_else(|| "Didn't run".into());
                self.set(i, ItemStatus::Failed, Some(&msg));
            }
            storage::record(i, &now);
            match i.status {
                ItemStatus::Done => self.summary.updated += 1,
                ItemStatus::Failed => self.summary.failed += 1,
                _ => self.summary.skipped += 1,
            }
            self.summary.reboot_recommended |= i.reboot_needed;
        }
        self.settings.last_updated = Some(now);
        self.settings.save();
        (items, std::mem::take(&mut self.summary))
    }

    /// The admin helper's batch, then the apps it hands back to install as you. Returns notes for the summary.
    fn admin_lane(&self, items: &mut [UpdateItem], stamp: &str, restore_point: bool) -> Vec<String> {
        let mut notes = Vec::new();
        if !self.stop.requested() {
            self.run_admin(items, stamp, restore_point, &mut notes);
            let has_local_retries = items.iter().any(|i| i.retry_locally && i.source == UpdateSource::Apps);
            let snap = has_local_retries.then(path_health::take);
            let mut ran_local = false;
            for i in items.iter_mut() {
                if i.retry_locally && i.source == UpdateSource::Apps && !self.stopped(i) {
                    self.retry_locally(i);
                    ran_local = true;
                }
            }
            if let (Some(snap), true) = (snap, ran_local) {
                let plan = path_health::plan(&snap, &path_health::user_path_entries(), &path_health::links_dir(), &path_health::packages_dir());
                let fixes = if plan.is_empty() { Vec::new() } else { path_health::apply(&plan) };
                self.log(&format!("=== PATH check (after user-scope updates)\n{}", if fixes.is_empty() { "All commands still reachable".to_string() } else { fixes.join("\n") }));
                if !fixes.is_empty() {
                    notes.push(format!("{}.", fixes.join(". ")));
                }
            }
        }
        self.say(ADMIN, "");
        notes
    }

    /// The as-you tools whose source `take` accepts, in a fixed order: Scoop, npm, pip, rustup, Claude Code.
    fn user_lane(&self, items: &mut [UpdateItem], take: &dyn Fn(UpdateSource) -> bool, settings: &mut Settings, notes: &mut Vec<String>, stamp: &str) {
        if take(UpdateSource::Scoop) {
            for i in items.iter_mut().filter(|i| i.source == UpdateSource::Scoop) {
                if !self.stopped(i) {
                    self.run_scoop(i);
                }
            }
        }
        if take(UpdateSource::Node) {
            let npm = tools::npm();
            for i in items.iter_mut().filter(|i| i.source == UpdateSource::Node) {
                let args = vec!["install".to_string(), "-g".into(), format!("{}@{}", i.id, i.available)];
                self.run_simple(i, npm.as_deref(), &args, 15);
                if i.status == ItemStatus::Done && i.output.iter().any(|l| contains_ic(l, "install-scripts")) {
                    i.result = Some("Updated. npm skipped a dependency's install script (its allowScripts setting); if the tool misbehaves, reinstall it with --allow-scripts.".into());
                    (self.changed)(i);
                }
            }
        }
        if take(UpdateSource::Python) {
            let py: Vec<usize> = (0..items.len()).filter(|&k| items[k].source == UpdateSource::Python).collect();
            self.run_python(items, &py, stamp, settings, notes);
        }
        if take(UpdateSource::Rust) {
            let rustup = tools::rustup();
            let mut rust: Vec<usize> = (0..items.len()).filter(|&k| items[k].source == UpdateSource::Rust).collect();
            rust.sort_by_key(|&k| if items[k].id == "rustup" { 0 } else { 1 });
            for k in rust {
                let args: Vec<String> = if items[k].id == "rustup" { vec!["self".into(), "update".into()] } else { vec!["update".into(), items[k].id.clone()] };
                self.run_simple(&mut items[k], rustup.as_deref(), &args, 20);
            }
        }
        if take(UpdateSource::ClaudeCode) {
            let claude = tools::claude();
            for i in items.iter_mut().filter(|i| i.source == UpdateSource::ClaudeCode) {
                self.run_simple(i, claude.as_deref(), &["update".to_string()], 10);
            }
        }
        self.say(USER, "");
    }

    fn run_admin(&self, items: &mut [UpdateItem], stamp: &str, restore_point: bool, notes: &mut Vec<String>) {
        let job = WorkerJob {
            stamp: stamp.to_string(),
            items: items.iter().map(JobItem::from).collect(),
            path: Some(path_health::take()),
            progress_file: storage::jobs().join(format!("progress-{stamp}.jsonl")).to_string_lossy().into_owned(),
            log_file: self.summary.log_file.clone(),
            requesting_user_sid: tools::current_user_sid(),
            restore_point,
            stop_file: self.stop.file.lock().unwrap().as_ref().map(|p| p.to_string_lossy().into_owned()),
        };
        let job_path = storage::jobs().join(format!("job-{stamp}.json"));
        let _ = std::fs::write(&job_path, serde_json::to_string(&job).unwrap_or_default());

        self.say(ADMIN, "Waiting for you to allow admin access…");
        let p = match worker::launch(&job_path) {
            Ok(p) => p,
            Err(e) => {
                let _ = std::fs::remove_file(&job_path);
                let declined = e == "declined";
                for i in items.iter_mut() {
                    self.set(i, ItemStatus::Skipped, Some(if declined { "Skipped: admin access was declined" } else { "Skipped: the admin helper didn't start" }));
                }
                if !declined {
                    storage::write_error(&format!("Admin helper didn't start: {e}"));
                }
                notes.push(if declined {
                    "App, Chocolatey and Windows updates were skipped because admin access was declined.".into()
                } else {
                    format!("App, Chocolatey and Windows updates were skipped because the admin helper didn't start: {e}")
                });
                return;
            }
        };

        self.say(ADMIN, "Updating apps…");
        let mut reader = ProgressReader::new(&job.progress_file);
        let mut finished = false;
        while !finished {
            std::thread::sleep(worker::POLL);
            let exited = p.has_exited();
            for e in reader.read_new() {
                if e.finished {
                    finished = true;
                    break;
                }
                match (e.key.as_deref(), e.message.as_deref()) {
                    (Some("status"), Some(m)) => {
                        self.say(ADMIN, m);
                        continue;
                    }
                    (Some("path-health" | "restore-point"), Some(m)) => {
                        notes.push(m.to_string());
                        continue;
                    }
                    _ => {}
                }
                let Some(k) = (0..items.len()).find(|&k| Some(items[k].key()) == e.key) else { continue };
                let item = &mut items[k];
                item.retry_locally = e.retry_locally;
                item.reboot_needed |= e.reboot;
                if let Some(o) = e.output {
                    item.output = o;
                }
                self.set(item, e.status, e.message.as_deref());
                if e.status == ItemStatus::Running {
                    self.say(ADMIN, &format!("Installing {}…", items[k].name));
                }
            }
            if exited && !finished {
                // One last read for anything written just before it exited.
                finished = true;
                for e in reader.read_new() {
                    if let Some(k) = (0..items.len()).find(|&k| Some(items[k].key()) == e.key) {
                        items[k].retry_locally = e.retry_locally;
                        items[k].reboot_needed |= e.reboot;
                        if let Some(o) = e.output {
                            items[k].output = o;
                        }
                        self.set(&mut items[k], e.status, e.message.as_deref());
                    }
                }
            }
        }
        for i in items.iter_mut() {
            if matches!(i.status, ItemStatus::Queued | ItemStatus::Running) && !i.retry_locally {
                self.set(i, ItemStatus::Failed, Some("The admin helper stopped before finishing this one. The log has details."));
            }
        }
        for _ in 0..20 {
            if p.has_exited() {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let _ = std::fs::remove_file(&job_path);
        let _ = std::fs::remove_file(&job.progress_file);
    }

    fn retry_locally(&self, item: &mut UpdateItem) {
        self.set(item, ItemStatus::Running, Some("Installing as you…"));
        self.say(ADMIN, &format!("Installing {} as you…", item.name));
        // The window itself may be elevated (a "run as administrator" setting on the exe), so this borrows
        // Explorer's token to really run as the user.
        let mut r = proc::run_as_user(&tools::winget(), &winget::upgrade_args(item, false), minutes(45));
        let mut o = winget::classify(r.exit_code, &r.output, false);
        if o == WingetOutcome::RetryForce {
            self.log_block(&format!("=== {} [{}] (as the user)", item.name, item.id), &r);
            r = proc::run_as_user(&tools::winget(), &winget::upgrade_args(item, true), minutes(45));
            self.log_block(&format!("=== {} [{}] (as the user, --force)", item.name, item.id), &r);
            o = winget::classify(r.exit_code, &r.output, false);
        } else {
            self.log_block(&format!("=== {} [{}] (as the user)", item.name, item.id), &r);
        }
        keep(item, &r);
        item.reboot_needed |= o == WingetOutcome::OkReboot;
        let (status, msg) = match o {
            WingetOutcome::Ok | WingetOutcome::OkReboot => (ItemStatus::Done, "Updated (as you, without admin)".to_string()),
            WingetOutcome::AlreadyCurrent => (ItemStatus::Done, "Already up to date".to_string()),
            WingetOutcome::InUse => (ItemStatus::Failed, "A file was in use. Close the app and try again.".to_string()),
            _ => (ItemStatus::Failed, format!("Didn't install as you either: {}", winget::failure_reason(&r))),
        };
        self.set(item, status, Some(msg.as_str()));
    }

    fn run_scoop(&self, item: &mut UpdateItem) {
        let Some(script) = ScoopSource::update_script(item) else {
            self.set(item, ItemStatus::Failed, Some("Unexpected Scoop app name"));
            return;
        };
        self.set(item, ItemStatus::Running, Some("Installing…"));
        self.say(USER, &format!("Updating {}…", item.name));
        let r = proc::powershell(&script, minutes(20), None);
        self.log_block(&format!("=== {} (Scoop)", item.name), &r);
        keep(item, &r);
        let msg = if r.ok() { "Updated".to_string() } else { format!("Didn't install: {}", r.last_line().unwrap_or_else(|| format!("exit {}", r.exit_code))) };
        self.set(item, if r.ok() { ItemStatus::Done } else { ItemStatus::Failed }, Some(&msg));
    }

    fn run_simple(&self, item: &mut UpdateItem, exe: Option<&str>, args: &[String], timeout_min: u64) {
        if self.stopped(item) {
            return;
        }
        let Some(exe) = exe else {
            self.set(item, ItemStatus::Failed, Some("The tool was not found"));
            return;
        };
        self.set(item, ItemStatus::Running, Some("Installing…"));
        self.say(USER, &format!("Updating {}…", item.name));
        let file = std::path::Path::new(exe).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let r = proc::run_simple(exe, args, minutes(timeout_min));
        self.log_block(&format!("=== {}: {file} {}", item.name, args.join(" ")), &r);
        keep(item, &r);
        let msg = if r.ok() { "Updated".to_string() } else { format!("Didn't install: {}", r.last_line().unwrap_or_else(|| format!("exit {}", r.exit_code))) };
        self.set(item, if r.ok() { ItemStatus::Done } else { ItemStatus::Failed }, Some(&msg));
    }

    fn py(&self, py: &str, args: &[String], minutes_: u64) -> ProcResult {
        let r = proc::run_simple(py, args, Duration::from_secs(minutes_ * 60));
        self.log_block(&format!("=== python {}", args.join(" ")), &r);
        r
    }

    /// Runs `pip install --dry-run --report -` for `specs` and logs a compact plan summary instead of full PyPI READMEs.
    fn check_pip_plan(&self, py: &str, scope: Option<&str>, specs: &[String], picked: &HashSet<String>, before: &BTreeMap<String, (String, String)>) -> Option<Vec<String>> {
        let mut dry = pip_install(scope, true);
        dry.extend(["--dry-run", "--quiet", "--report", "-"].map(String::from));
        dry.extend(specs.iter().cloned());
        let r = proc::run_simple(py, &dry, minutes(10));
        if let Some(planned) = PythonSource::parse_plan(&r.output) {
            let list: Vec<String> = planned.iter().map(|(n, v)| format!("{n}=={v}")).collect();
            self.log(&format!("=== python {} -> {} (exit {})", dry.join(" "), if list.is_empty() { "nothing to change".into() } else { list.join(", ") }, r.exit_code));
            Some(PythonSource::risky_plan_changes(&planned, picked, before))
        } else {
            let tail = r.tail(8).join("\n");
            self.log(&format!("=== python {}\n{}{}\nexit {}", dry.join(" "), tail, if tail.is_empty() { "" } else { "\n" }, r.exit_code));
            None
        }
    }

    fn run_python(&self, items: &mut [UpdateItem], idx: &[usize], stamp: &str, settings: &mut Settings, notes: &mut Vec<String>) {
        if idx.is_empty() {
            return;
        }
        if self.stop.requested() {
            for &k in idx {
                self.stopped(&mut items[k]);
            }
            return;
        }
        // Each Python gets its own snapshot, plan check and rollback, so a second Python's packages never mix with
        // the main one's.
        let main = tools::python();
        let mut by_python: Vec<(Option<String>, Vec<usize>)> = Vec::new();
        for &k in idx {
            match by_python.iter_mut().find(|(p, _)| *p == items[k].python) {
                Some((_, v)) => v.push(k),
                None => by_python.push((items[k].python.clone(), vec![k])),
            }
        }
        for (python, batch) in by_python {
            let tag = if python.is_some() { batch.first().and_then(|&k| items[k].python_version.clone()) } else { None };
            let Some(py) = python.or_else(|| main.clone()) else {
                for &k in &batch {
                    self.set(&mut items[k], ItemStatus::Failed, Some("Python was not found"));
                }
                continue;
            };
            self.run_python_on(&py, tag.as_deref(), items, &batch, stamp, settings, notes);
        }
    }

    /// Updates one Python's packages. `tag` ("3.15") marks a Python other than the main one: its snapshot files
    /// get their own names, it never becomes the "last snapshot" that Roll back restores, and the tool tests are
    /// skipped, since they test the main Python's tools.
    #[allow(clippy::too_many_arguments)]
    fn run_python_on(&self, py: &str, tag: Option<&str>, items: &mut [UpdateItem], idx: &[usize], stamp: &str, settings: &mut Settings, notes: &mut Vec<String>) {
        let file_stamp = match tag {
            Some(t) => format!("{stamp}-py{t}"),
            None => stamp.to_string(),
        };
        let test = settings.test_after_update && tag.is_none();

        // Snapshot both locations so any package can go back exactly where it was.
        self.say(USER, &match tag {
            Some(t) => format!("Saving a snapshot of your Python {t} packages…"),
            None => "Saving a snapshot of your Python packages…".to_string(),
        });
        let snap_script = storage::root().join("snapshot.py");
        let _ = std::fs::write(&snap_script, super::dev::SNAPSHOT_SCRIPT);
        let mut before: BTreeMap<String, (String, String)> = BTreeMap::new();
        if let Some((user, env)) = PythonSource::parse_snapshot(&self.py(py, &[snap_script.to_string_lossy().into_owned()], 3).output) {
            let user_file = storage::snapshots().join(format!("pip-{file_stamp}-user.txt"));
            let _ = std::fs::write(&user_file, user.join("\r\n"));
            let _ = std::fs::write(storage::snapshots().join(format!("pip-{file_stamp}-env.txt")), env.join("\r\n"));
            if tag.is_none() {
                settings.last_pip_snapshot = Some(user_file.to_string_lossy().into_owned());
                settings.save();
            }
            for line in env.iter().chain(user.iter()) {
                before.extend(PythonSource::parse_freeze(line));
            }
        }

        let baseline = test.then(|| {
            self.say(USER, "Testing your tools before updating…");
            let b = smoke::run(py, None);
            self.log(&format!("=== baseline test\n{}", b.raw));
            b
        });

        let mut groups: Vec<(Option<String>, Vec<usize>)> = Vec::new();
        for &k in idx {
            match groups.iter_mut().find(|(s, _)| *s == items[k].scope) {
                Some((_, v)) => v.push(k),
                None => groups.push((items[k].scope.clone(), vec![k])),
            }
        }
        for (scope, batch) in &groups {
            if self.stop.requested() {
                for &k in batch {
                    self.stopped(&mut items[k]);
                }
                continue;
            }
            let spec_of = |i: &UpdateItem| format!("{}=={}", i.id, i.available);
            let specs: Vec<String> = batch.iter().map(|&k| spec_of(&items[k])).collect();
            let picked: HashSet<String> = batch.iter().map(|&k| normalize(&items[k].id)).collect();
            // Look at the whole plan first: a dependency pulled along must not jump a major version or go backwards.
            self.say(USER, "Checking what the Python update would change…");
            let mut install_batch = batch.clone();
            if let Some(risky) = self.check_pip_plan(py, scope.as_deref(), &specs, &picked, &before)
                && !risky.is_empty() {
                    let (kept, isolated) = isolate_risky_batch(batch, risky, &mut |k| {
                        let single_picked = HashSet::from([normalize(&items[k].id)]);
                        self.check_pip_plan(py, scope.as_deref(), &[spec_of(&items[k])], &single_picked, &before)
                    });
                    for (k, why) in isolated {
                        let list = why.join(", ");
                        self.set(&mut items[k], ItemStatus::Skipped, Some(&format!("Not installed: this would also change {list}, which nobody picked (a major version or a downgrade).")));
                        notes.push(format!("Skipped {} because pip would also have changed {list}.", items[k].name));
                    }
                    if kept.is_empty() {
                        continue;
                    }
                    if kept.len() < batch.len() {
                        let safe_specs: Vec<String> = kept.iter().map(|&k| spec_of(&items[k])).collect();
                        let safe_picked: HashSet<String> = kept.iter().map(|&k| normalize(&items[k].id)).collect();
                        if let Some(comb_risky) = self.check_pip_plan(py, scope.as_deref(), &safe_specs, &safe_picked, &before)
                            && !comb_risky.is_empty() {
                                let list = comb_risky.join(", ");
                                for &k in &kept {
                                    self.set(&mut items[k], ItemStatus::Skipped, Some(&format!("Not installed: together these would also change {list}, which nobody picked (a major version or a downgrade).")));
                                }
                                notes.push(format!("Some Python updates were skipped because pip would also have changed {list}."));
                                continue;
                            }
                    }
                    install_batch = kept;
                }
            if self.stop.requested() {
                for &k in &install_batch {
                    self.stopped(&mut items[k]);
                }
                continue;
            }
            let install_specs: Vec<String> = install_batch.iter().map(|&k| spec_of(&items[k])).collect();
            self.say(USER, "Updating Python packages…");
            for &k in &install_batch {
                self.set(&mut items[k], ItemStatus::Running, Some("Installing…"));
            }
            let mut args = pip_install(scope.as_deref(), true);
            args.extend(install_specs);
            if self.py(py, &args, 40).ok() {
                for &k in &install_batch {
                    self.set(&mut items[k], ItemStatus::Done, Some("Updated"));
                }
            } else {
                // One bad package should not hold back the rest.
                for &k in &install_batch {
                    if self.stopped(&mut items[k]) {
                        continue;
                    }
                    let mut one = pip_install(scope.as_deref(), true);
                    one.push(spec_of(&items[k]));
                    let r = self.py(py, &one, 20);
                    keep(&mut items[k], &r);
                    let msg = if r.ok() { "Updated".to_string() } else { format!("Didn't install: {}", r.last_line().unwrap_or_default()) };
                    self.set(&mut items[k], if r.ok() { ItemStatus::Done } else { ItemStatus::Failed }, Some(&msg));
                }
            }
        }

        let mut changed: BTreeMap<String, usize> = idx.iter().filter(|&&k| items[k].status == ItemStatus::Done).map(|&k| (normalize(&items[k].id), k)).collect();
        if changed.is_empty() {
            return;
        }
        // If an update broke another package's version rule, put that package back.
        let check = self.py(py, &["-m", "pip", "check", "--disable-pip-version-check"].map(String::from), 3);
        for c in PythonSource::parse_pip_check(&check.output) {
            let key = normalize(&c.have);
            if let (Some(&k), Some((old_name, old_version))) = (changed.get(&key), before.get(&key)) {
                let mut args = pip_install(items[k].scope.as_deref(), false);
                args.push(format!("{old_name}=={old_version}"));
                self.py(py, &args, 10);
                self.set(&mut items[k], ItemStatus::Skipped, Some(&format!("Kept at {old_version}: {} needs {}", c.package, c.requirement)));
                changed.remove(&key);
            }
        }
        // Playwright needs a matching browser build, but only fetch one if this PC already used it.
        if changed.contains_key("playwright") && playwright_chromium_installed() {
            self.say(USER, "Updating Playwright's browser…");
            self.py(py, &["-m", "playwright", "install", "chromium"].map(String::from), 15);
        }
        if !test || changed.is_empty() {
            return;
        }
        self.say(USER, "Testing your tools after updating…");
        let after = smoke::run(py, None);
        self.log(&format!("=== test after updating\n{}", after.raw));
        let broke = smoke::new_failures(baseline.as_ref(), &after);
        if broke.is_empty() {
            let total = after.passed.len() + after.failed.len();
            notes.push(if after.ran && total > 0 {
                format!("Your tools passed {} of {total} checks after the Python update.", after.passed.len())
            } else {
                "No tool checks applied to this PC.".into()
            });
            return;
        }
        // Roll back the major versions first (the usual culprit); if that isn't enough, everything.
        let broke_text = broke.join(", ");
        let majors: Vec<usize> = changed.values().copied().filter(|&k| items[k].is_major).collect();
        if !majors.is_empty() && majors.len() < changed.len() {
            self.say(USER, "A check failed. Rolling back the major-version packages…");
            self.roll_back(py, items, &majors, &before);
            let retest = smoke::run(py, None);
            if smoke::new_failures(baseline.as_ref(), &retest).is_empty() {
                let names: Vec<String> = majors.iter().map(|&k| items[k].name.clone()).collect();
                for &k in &majors {
                    self.set(&mut items[k], ItemStatus::Failed, Some(&format!("Rolled back: the {broke_text} check failed after this update")));
                }
                notes.push(format!("The {broke_text} check failed after updating, so {} went back to the old version. Everything passes again.", names.join(", ")));
                return;
            }
        }
        self.say(USER, "A check failed. Rolling back the Python update…");
        let all: Vec<usize> = changed.values().copied().collect();
        self.roll_back(py, items, &all, &before);
        for &k in &all {
            self.set(&mut items[k], ItemStatus::Failed, Some(&format!("Rolled back: the {broke_text} check failed after updating")));
        }
        let fin = smoke::run(py, None);
        notes.push(if smoke::new_failures(baseline.as_ref(), &fin).is_empty() {
            format!("The {broke_text} check failed after the Python update, so it was rolled back. Everything passes again.")
        } else {
            format!("The {broke_text} check still fails after rolling back. Use \"Roll back the last Python update\" or check the log.")
        });
    }

    fn roll_back(&self, py: &str, items: &[UpdateItem], idx: &[usize], before: &BTreeMap<String, (String, String)>) {
        let mut scopes: Vec<Option<String>> = idx.iter().map(|&k| items[k].scope.clone()).collect();
        scopes.dedup();
        for scope in scopes {
            let pins: Vec<String> = idx
                .iter()
                .filter(|&&k| items[k].scope == scope)
                .filter_map(|&k| before.get(&normalize(&items[k].id)))
                .map(|(n, v)| format!("{n}=={v}"))
                .collect();
            if !pins.is_empty() {
                let mut args = pip_install(scope.as_deref(), false);
                args.extend(pins);
                self.py(py, &args, 30);
            }
        }
    }
}

fn playwright_chromium_installed() -> bool {
    let v = tools::env("PLAYWRIGHT_BROWSERS_PATH");
    let root = if v.is_empty() { tools::local_app_data().join("ms-playwright") } else { PathBuf::from(v) };
    std::fs::read_dir(root).map(|rd| rd.flatten().any(|e| e.file_name().to_string_lossy().starts_with("chromium"))).unwrap_or(false)
}

/// Splits a pip batch that showed `batch_risky` changes into `(safe_to_keep, risky_per_item)`.
/// When multiple packages were checked together, tests each alone so one risky package never blocks safe siblings.
/// If every single item looked safe on its own, skips the combined batch with `batch_risky`.
pub fn isolate_risky_batch(batch: &[usize], batch_risky: Vec<String>, single_check: &mut dyn FnMut(usize) -> Option<Vec<String>>) -> (Vec<usize>, Vec<(usize, Vec<String>)>) {
    if batch.len() <= 1 {
        return (Vec::new(), batch.iter().map(|&k| (k, batch_risky.clone())).collect());
    }
    let mut kept = Vec::new();
    let mut isolated = Vec::new();
    for &k in batch {
        match single_check(k) {
            Some(r) if !r.is_empty() => isolated.push((k, r)),
            _ => kept.push(k),
        }
    }
    if isolated.is_empty() {
        return (Vec::new(), batch.iter().map(|&k| (k, batch_risky.clone())).collect());
    }
    (kept, isolated)
}

/// Puts packages back to a snapshot: the user-site file with --user, its "-env" twin without.
pub fn restore_snapshot(user_snapshot: &str) -> ProcResult {
    let Some(py) = tools::python() else { return ProcResult::new(-1, "Python was not found", false) };
    let env_snapshot = user_snapshot.replace("-user.txt", "-env.txt");
    let mut last = ProcResult::new(0, "Nothing to restore", false);
    for (file, scope) in [(user_snapshot.to_string(), Some("user")), (env_snapshot.clone(), None)] {
        let empty = std::fs::metadata(&file).map(|m| m.len() == 0).unwrap_or(true);
        if empty || (scope.is_none() && file == user_snapshot) {
            continue;
        }
        let mut args = pip_install(scope, false);
        args.extend(["-r".to_string(), file]);
        last = proc::run_simple(&py, &args, minutes(40));
        if !last.ok() {
            return last;
        }
    }
    last
}


#[cfg(test)]
mod tests {
    use super::*;

    fn admin(id: &str, source: UpdateSource) -> UpdateItem {
        let mut i = UpdateItem::new(source, id, id);
        i.needs_admin = true;
        i
    }

    #[test]
    fn tools_wait_only_for_what_they_need() {
        let apps = [admin("Google.Chrome", UpdateSource::Apps), admin("Obsidian.Obsidian", UpdateSource::Apps)];
        assert!(wait_for_admin(&apps, false).is_empty());
        assert_eq!(wait_for_admin(&apps, true), HashSet::from([UpdateSource::Python]));
        assert!(wait_for_admin(&[], true).is_empty());
        let node = wait_for_admin(&[admin("OpenJS.NodeJS.LTS", UpdateSource::Apps)], false);
        assert!(node.contains(&UpdateSource::Node) && node.contains(&UpdateSource::ClaudeCode) && !node.contains(&UpdateSource::Rust));
        assert!(wait_for_admin(&[admin("Python.Python.3.14", UpdateSource::Apps)], false).contains(&UpdateSource::Python));
        assert!(wait_for_admin(&[admin("Rustlang.Rustup", UpdateSource::Apps)], false).contains(&UpdateSource::Rust));
        assert!(wait_for_admin(&[admin("git", UpdateSource::Chocolatey)], false).contains(&UpdateSource::Scoop));
        assert!(wait_for_admin(&[admin("GitHub.cli", UpdateSource::Apps)], false).is_empty());
        assert!(wait_for_admin(&[admin("RustDesk.RustDesk", UpdateSource::Apps)], false).is_empty());
    }

    #[test]
    fn risky_pip_package_is_isolated_from_safe_siblings() {
        let batch = [0usize, 1, 2];
        let (kept, skipped) = isolate_risky_batch(&batch, vec!["av 18 -> 19".into()], &mut |k| {
            Some(if k == 1 { vec!["av 18 -> 19".into()] } else { Vec::new() })
        });
        assert_eq!(kept, [0, 2]);
        assert_eq!(skipped, [(1, vec!["av 18 -> 19".into()])]);

        // Combined conflict where every individual item passes stays blocked as a batch.
        let (kept2, skipped2) = isolate_risky_batch(&batch, vec!["conflict".into()], &mut |_| Some(Vec::new()));
        assert!(kept2.is_empty());
        assert_eq!(skipped2.len(), 3);
    }
}
