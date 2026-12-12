//! `Repo`'s helpers for other tools, on throwaway git repos: line counts per file, one
//! file's patch cut to a budget, and the newest tag.

use std::fs;
use std::path::Path;
use std::process::Command;

use assertrust_git::{Classifier, DiffStat, Repo};

/// git in `dir`, isolated from the developer's config. Returns stdout, trimmed.
fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "Dev")
        .env("GIT_AUTHOR_EMAIL", "dev@example.com")
        .env("GIT_COMMITTER_NAME", "Dev")
        .env("GIT_COMMITTER_EMAIL", "dev@example.com")
        .output()
        .expect("run git");
    assert!(output.status.success(), "git {args:?}: {output:?}");
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

fn commit(dir: &Path, message: &str) -> String {
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", message]);
    git(dir, &["rev-parse", "HEAD"])
}

/// Two commits: the second edits a file, renames one, adds a binary file and deletes one.
fn repo() -> (tempfile::TempDir, String, String) {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    git(dir, &["init", "-q", "-b", "main"]);
    fs::write(dir.join("app.ts"), "one\ntwo\nthree\n").unwrap();
    let long: String = (0..40).map(|i| format!("line {i}\n")).collect();
    fs::write(dir.join("old name.ts"), &long).unwrap();
    fs::write(dir.join("gone.md"), "bye\n").unwrap();
    let before = commit(dir, "first");
    fs::write(dir.join("app.ts"), "one\n2\nthree\nfour\n").unwrap();
    fs::rename(dir.join("old name.ts"), dir.join("new name.ts")).unwrap();
    fs::write(dir.join("logo.png"), [0u8, 159, 146, 150, 0, 1]).unwrap();
    fs::remove_file(dir.join("gone.md")).unwrap();
    let after = commit(dir, "second");
    (temp, before, after)
}

#[test]
fn counts_lines_per_file() {
    let (temp, before, after) = repo();
    let repo = Repo::open(temp.path()).unwrap();
    let stat = |path: &str, added, deleted, binary| DiffStat {
        path: path.to_owned(),
        added,
        deleted,
        binary,
    };
    assert_eq!(
        repo.diff_stats(&before, &after).unwrap(),
        [
            stat("app.ts", 2, 1, false),
            stat("gone.md", 0, 1, false),
            stat("logo.png", 0, 0, true),
            stat("new name.ts", 0, 0, false),
        ]
    );
}

#[test]
fn a_patch_is_cut_at_a_line_end_within_its_budget() {
    let (temp, before, after) = repo();
    let repo = Repo::open(temp.path()).unwrap();
    let files = repo
        .compare(&before, &after, &Classifier::default())
        .unwrap()
        .files;
    let app = files.iter().find(|file| file.path() == "app.ts").unwrap();

    let whole = repo.patch(&before, &after, app, 10_000).unwrap();
    assert!(!whole.is_cut());
    assert!(
        whole.text.starts_with("diff --git a/app.ts b/app.ts\n"),
        "{}",
        whole.text
    );
    assert!(whole.text.contains("\n-two\n+2\n"), "{}", whole.text);
    assert!(whole.text.ends_with("+four\n"), "{}", whole.text);
    assert_eq!(whole.full_len, whole.text.len());

    let cut = repo.patch(&before, &after, app, 40).unwrap();
    assert!(cut.is_cut());
    assert_eq!(cut.full_len, whole.full_len);
    assert!(
        cut.text.len() <= 40 && cut.text.ends_with('\n'),
        "{:?}",
        cut.text
    );
    assert!(whole.text.starts_with(&cut.text));

    // A rename shows as one, with no lines changed; only that file's patch.
    let renamed = files
        .iter()
        .find(|file| file.path() == "new name.ts")
        .unwrap();
    let patch = repo.patch(&before, &after, renamed, 10_000).unwrap();
    assert!(
        patch
            .text
            .contains("rename from old name.ts\nrename to new name.ts"),
        "{}",
        patch.text
    );
    assert!(!patch.text.contains("app.ts"), "{}", patch.text);

    let logo = files.iter().find(|file| file.path() == "logo.png").unwrap();
    let patch = repo.patch(&before, &after, logo, 10_000).unwrap();
    assert!(patch.text.contains("Binary files"), "{}", patch.text);
}

#[test]
fn finds_the_newest_reachable_tag() {
    let (temp, before, after) = repo();
    let dir = temp.path();
    let repo = Repo::open(dir).unwrap();
    assert_eq!(repo.latest_tag("HEAD").unwrap(), None);

    git(dir, &["tag", "v0.1.0", &before]);
    assert_eq!(repo.latest_tag("HEAD").unwrap().as_deref(), Some("v0.1.0"));
    // Annotated tags count too, and a tag on the commit itself is the newest.
    git(dir, &["tag", "-a", "v0.2.0", "-m", "Release", &after]);
    assert_eq!(repo.latest_tag("HEAD").unwrap().as_deref(), Some("v0.2.0"));
    assert_eq!(repo.latest_tag(&before).unwrap().as_deref(), Some("v0.1.0"));
    // A tag on another branch isn't reachable.
    git(dir, &["checkout", "-q", "-b", "side", &before]);
    fs::write(dir.join("side.ts"), "side\n").unwrap();
    commit(dir, "side");
    git(dir, &["tag", "v9.0.0"]);
    assert_eq!(repo.latest_tag(&after).unwrap().as_deref(), Some("v0.2.0"));

    assert!(repo.latest_tag("no-such-rev").is_err());
}
