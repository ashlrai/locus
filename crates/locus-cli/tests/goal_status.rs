//! Behavior contract of `locus goal status`: it reports the milestones of the
//! nearest `GOALS.md` and never presents built-in numbers as the user's file.
#![cfg(unix)]

#[allow(clippy::duplicate_mod)] // shared by every test binary
mod common;
use common::{stderr as err, stdout as out};
use serde_json::Value;
use std::path::Path;
use std::process::{Command, Output};

fn goal(home: &Path, cwd: &Path, json: bool) -> Output {
    let mut args = vec!["goal", "status"];
    if json {
        args.push("--json");
    }
    Command::new(env!("CARGO_BIN_EXE_locus"))
        .args(args)
        .env("LOCUS_HOME", home)
        .env("NO_COLOR", "1")
        .current_dir(cwd)
        .output()
        .unwrap()
}

const GOALS: &str = "# Goals\n\n\
### M1 — Core · **done**\n- [x] one\n- [X] two\n\n\
### M2 — Polish · **mostly done**\n* [x] a\n  - [ ] indented item\n- [ ] b\n\n\
### M3 — Scale · in progress\n- [ ] x\n- not a task\n\n\
### M4 — Later · future\n\n\
### M5 — Mystery\n- [x] y\n";

#[test]
fn nearest_goals_md_is_parsed_into_states_and_counts() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("GOALS.md"), GOALS).unwrap();
    let sub = dir.path().join("a/b");
    std::fs::create_dir_all(&sub).unwrap();

    let o = goal(home.path(), &sub, true);
    assert!(o.status.success(), "{}", err(&o));
    let v: Value = serde_json::from_str(&out(&o)).unwrap();
    assert_eq!(v["schema"], "locus.goal.status.v1");
    assert_eq!(v["source"], "goals_md", "found from a nested cwd");
    let got: Vec<(String, String, u64, u64, u64)> = v["milestones"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| {
            (
                m["id"].as_str().unwrap().into(),
                m["state"].as_str().unwrap().into(),
                m["done"].as_u64().unwrap(),
                m["total"].as_u64().unwrap(),
                m["remaining"].as_u64().unwrap(),
            )
        })
        .collect();
    let row = |id: &str, state: &str, d, t, r| (id.to_string(), state.to_string(), d, t, r);
    assert_eq!(
        got,
        [
            row("M1", "done", 2, 2, 0),
            // The indented item is still a task of M2.
            row("M2", "mostly_done", 1, 3, 2),
            row("M3", "in_progress", 0, 1, 1),
            row("M4", "future", 0, 0, 0),
            row("M5", "unknown", 1, 1, 0),
        ]
    );
    assert_eq!(v["totals"]["done"], 4);
    assert_eq!(v["totals"]["total"], 7);
    assert_eq!(v["totals"]["remaining"], 3);
}

#[test]
fn goals_md_without_milestone_sections_never_shows_built_in_progress() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("GOALS.md"), "# Goals\n\n- [x] loose item\n").unwrap();

    let v: Value = serde_json::from_str(&out(&goal(home.path(), dir.path(), true))).unwrap();
    assert_eq!(v["source"], "goals_md");
    assert_eq!(v["milestones"].as_array().unwrap().len(), 0, "{v}");
    assert_eq!(v["totals"]["total"], 0);

    let text = out(&goal(home.path(), dir.path(), false));
    assert!(text.contains("no milestones found"), "{text}");
    assert!(text.contains("### M1"), "names the section format: {text}");
}

#[test]
fn without_a_goals_file_the_embedded_milestones_are_labelled_as_such() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let v: Value = serde_json::from_str(&out(&goal(home.path(), dir.path(), true))).unwrap();
    assert_eq!(v["source"], "embedded");
    assert!(v["path"].is_null());
    assert!(!v["milestones"].as_array().unwrap().is_empty());
    let text = out(&goal(home.path(), dir.path(), false));
    assert!(text.contains("embedded milestones"), "{text}");
}
