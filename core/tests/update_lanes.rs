//! A stopped run goes through both lanes (the admin helper's and the as-you tools') without starting anything:
//! every item comes back skipped, in the order it was asked for, and the run is recorded in a scratch data
//! folder, never the real one.

use toolbox_core::updater::model::{ItemStatus, UpdateItem, UpdateSource};
use toolbox_core::updater::run::{StopHandle, UpdateRun};
use toolbox_core::updater::storage::Settings;

#[test]
fn a_stopped_run_skips_both_lanes_in_order() {
    let scratch = std::env::temp_dir().join(format!("st-lanes-{}", std::process::id()));
    std::fs::create_dir_all(&scratch).unwrap();
    // The only test in this binary, so nothing else reads the variable while it changes.
    unsafe { std::env::set_var("LOCALAPPDATA", &scratch) };

    let item = |source, id: &str, admin| {
        let mut i = UpdateItem::new(source, id, id);
        i.needs_admin = admin;
        i
    };
    let items = vec![
        item(UpdateSource::ClaudeCode, "claude-code", false),
        item(UpdateSource::Apps, "Git.Git", true),
        item(UpdateSource::Node, "docx", false),
        item(UpdateSource::Chocolatey, "visualstudio2026buildtools", true),
        item(UpdateSource::Scoop, "ffmpeg", false),
    ];
    let stop = StopHandle::default();
    stop.request();
    let changed = |_: &UpdateItem| {};
    let status = |_: &str| {};
    let mut run = UpdateRun::new(Settings { test_after_update: false, ..Settings::default() }, stop, &changed, &status);
    let (done, summary) = run.run(items.clone());

    let keys = |v: &[UpdateItem]| v.iter().map(UpdateItem::key).collect::<Vec<_>>();
    assert_eq!(keys(&done), keys(&items));
    let states: Vec<_> = done.iter().map(|i| (i.key(), i.status, i.result.clone())).collect();
    assert!(done.iter().all(|i| i.status == ItemStatus::Skipped), "{states:?}");
    assert_eq!(summary.skipped, 5);
    let csv = std::fs::read_to_string(scratch.join(r"SafeUpdater\runs.csv")).unwrap();
    assert_eq!(csv.lines().count(), 6, "{csv}");
    let _ = std::fs::remove_dir_all(&scratch);
}
