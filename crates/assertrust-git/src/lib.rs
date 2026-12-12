//! The input layer of assertrust (`docs/architecture.md`, step 1).
//!
//! It turns "check this range / these staged changes / these edits" into before/after
//! comparisons, plus the commits that produced them, with every changed file labelled by
//! kind (test, gate, source, …). It shells out to `git` and knows nothing about tests or
//! rules, so other tools can reuse it.
//!
//! ```no_run
//! use assertrust_git::{Classifier, Mode, Repo};
//!
//! let repo = Repo::open(".".as_ref())?;
//! let analysis = repo.analyze(&Mode::Range("main...HEAD".into()), &Classifier::default())?;
//! for step in &analysis.steps {
//!     println!("{} touches {} files", step.commit.short_sha(), step.comparison.files.len());
//!     for file in &step.comparison.files {
//!         let contents = repo.read_file(&step.comparison.after, file.path())?;
//!     }
//! }
//! # Ok::<(), assertrust_git::Error>(())
//! ```

mod classify;
mod diff;
mod error;
mod git;
mod mode;
mod model;

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Component, Path};

pub use crate::classify::Classifier;
pub use crate::error::Error;
pub use crate::mode::Mode;
pub use crate::model::{
    Analysis, ChangeStatus, Commit, Comparison, DiffStat, FileChange, FileKind, ModeKind, Patch,
    Rev, Step,
};

use crate::git::Git;
use crate::mode::Resolved;

/// A git repository, found from a directory inside it.
pub struct Repo {
    git: Git,
}

impl Repo {
    /// The repo containing `dir`.
    pub fn open(dir: &Path) -> Result<Self, Error> {
        Ok(Self {
            git: Git::open(dir)?,
        })
    }

    /// Works out what `mode` compares.
    pub fn analyze(&self, mode: &Mode, classifier: &Classifier) -> Result<Analysis, Error> {
        analyze(&self.git, mode, classifier)
    }

    /// The commit a check of `mode` starts from: the start of a `BASE..HEAD` range, or where
    /// the branch split off for a PR-style check (the merge-base). `None` for staged and
    /// worktree checks.
    pub fn base(&self, mode: &Mode) -> Result<Option<Rev>, Error> {
        Ok(match mode::resolve(&self.git, mode)? {
            Resolved::PerCommit { base, .. } => Some(Rev::Commit(base)),
            Resolved::PrStyle { base, head, .. } => {
                Some(Rev::Commit(self.git.merge_base(&base, &head)?))
            }
            Resolved::Staged | Resolved::WorkTree => None,
        })
    }

    /// The commits that landed on `head`'s branch, oldest first: its first-parent line after
    /// `base`, or the last `limit` commits on it. On a main branch that's one commit per
    /// merge or push, which is what `assertrust backtest` replays.
    pub fn first_parent(
        &self,
        base: Option<&str>,
        head: &str,
        limit: Option<usize>,
    ) -> Result<Vec<Commit>, Error> {
        self.git.first_parent(base, head, limit)
    }

    /// Whether `commit` can be a squash merge of `theirs` onto `ours`: `theirs` merges into
    /// `ours` without conflicts (GitHub merges no other way), and each file `commit` changed
    /// is one that merge changes too. Not that the files end up the same: a squash can
    /// differ a little from the plain merge (a PR stacked on another one, a last edit while
    /// merging). `None` when git can't say (no shared history, or a git older than 2.38).
    pub fn squashes(&self, ours: &str, theirs: &str, commit: &str) -> Option<bool> {
        let Some(merged) = self.git.merge_tree(ours, theirs).ok()? else {
            return Some(false);
        };
        let paths = |after: &str| -> Option<HashSet<String>> {
            let changes = self.git.diff_trees(ours, after).ok()?;
            Some(
                changes
                    .into_iter()
                    .flat_map(|change| change.before.into_iter().chain(change.after))
                    .collect(),
            )
        };
        Some(paths(commit)?.is_subset(&paths(&merged)?))
    }

    /// The URL of the `origin` remote, if there is one.
    pub fn origin_url(&self) -> Option<String> {
        self.git.origin_url()
    }

    /// The comparison between two commits, with every file that differs, classified. For
    /// checking whether a weakening one commit made is still there at another.
    pub fn compare(
        &self,
        before: &str,
        after: &str,
        classifier: &Classifier,
    ) -> Result<Comparison, Error> {
        Ok(Comparison {
            before: Rev::Commit(before.to_owned()),
            after: Rev::Commit(after.to_owned()),
            files: diff::classify(self.git.diff_trees(before, after)?, classifier),
        })
    }

    /// Lines added and deleted per file between two commits (SHAs, as [`Repo::resolve`]
    /// gives them), renames detected as in [`Repo::compare`], in git's order (by path).
    pub fn diff_stats(&self, before: &str, after: &str) -> Result<Vec<DiffStat>, Error> {
        self.git.numstat(before, after)
    }

    /// One changed file's patch between two commits (SHAs, as [`Repo::resolve`] gives
    /// them) with `git diff-tree -p`, at most `max_bytes` long: cut after the last whole
    /// line that fits. A rename is shown as one,
    /// with only the lines that changed. A binary file's patch is git's one line saying so.
    pub fn patch(
        &self,
        before: &str,
        after: &str,
        file: &FileChange,
        max_bytes: usize,
    ) -> Result<Patch, Error> {
        let paths: Vec<&str> = [file.path_before.as_deref(), file.path_after.as_deref()]
            .into_iter()
            .flatten()
            .collect();
        let mut text = self.git.patch(before, after, &paths)?;
        let full_len = text.len();
        if full_len > max_bytes {
            let mut end = text.floor_char_boundary(max_bytes);
            end = text[..end].rfind('\n').map_or(0, |at| at + 1);
            text.truncate(end);
        }
        Ok(Patch { text, full_len })
    }

    /// The newest tag reachable from `rev`, as `git describe --tags --abbrev=0` finds it
    /// (annotated or lightweight): the last release, for "what changed since". `None` when
    /// no tag is reachable, as in a repo with no tags or a shallow clone without the tagged
    /// commit. A `rev` git doesn't know is an error.
    pub fn latest_tag(&self, rev: &str) -> Result<Option<String>, Error> {
        let sha = self.git.rev_parse(rev)?;
        Ok(self.git.latest_tag(&sha))
    }

    /// The repo's git directory, shared by its worktrees (`.git`): a place no commit can
    /// write to, for what a change must not decide, like the judge's verdicts.
    pub fn git_dir(&self) -> Result<std::path::PathBuf, Error> {
        self.git.common_dir()
    }

    /// The repo's top-level directory (where `assertrust.toml` lives).
    pub fn root(&self) -> &Path {
        self.git.root()
    }

    /// The full SHA of the commit `rev` points to (a branch, tag, `HEAD~1`, …).
    pub fn resolve(&self, rev: &str) -> Result<String, Error> {
        self.git.rev_parse(rev)
    }

    /// A file's contents on one side of a comparison. `path` is relative to the repo root.
    /// `None` if the file doesn't exist there.
    pub fn read_file(&self, rev: &Rev, path: &str) -> Result<Option<String>, Error> {
        let bytes = match rev {
            Rev::Commit(sha) => self.git.read_blob(&format!("{sha}:{path}"))?,
            Rev::Index => self.git.read_blob(&format!(":0:{path}"))?,
            Rev::WorkTree => match fs::read(self.git.root().join(path)) {
                Ok(bytes) => Some(bytes),
                Err(err) if err.kind() == io::ErrorKind::NotFound => None,
                Err(err) => return Err(Error::new(format!("couldn't read `{path}`: {err}"))),
            },
        };
        bytes
            .map(|bytes| {
                String::from_utf8(bytes)
                    .map_err(|_| Error::new(format!("`{path}` isn't UTF-8 text")))
            })
            .transpose()
    }

    /// Several files' raw contents on one side of a comparison, in order, with one git call:
    /// `None` for a file that doesn't exist there (or is a directory). Bytes, so a file
    /// that isn't UTF-8 text is the caller's call to skip.
    pub fn read_files(&self, rev: &Rev, paths: &[String]) -> Result<Vec<Option<Vec<u8>>>, Error> {
        match rev {
            Rev::Commit(sha) => {
                let specs: Vec<String> = paths.iter().map(|path| format!("{sha}:{path}")).collect();
                self.git.read_blobs(&specs)
            }
            Rev::Index => {
                let specs: Vec<String> = paths.iter().map(|path| format!(":0:{path}")).collect();
                self.git.read_blobs(&specs)
            }
            Rev::WorkTree => paths
                .iter()
                .map(|path| {
                    let full = self.git.root().join(path);
                    if !full.is_file() {
                        return Ok(None);
                    }
                    fs::read(&full)
                        .map(Some)
                        .map_err(|err| Error::new(format!("couldn't read `{path}`: {err}")))
                })
                .collect(),
        }
    }

    /// The files on one side of a comparison whose contents match the extended regular
    /// expression `pattern`, among `pathspecs` (git pathspecs, like `*.ts`). On disk, files
    /// git ignores are left out.
    pub fn files_matching(
        &self,
        rev: &Rev,
        pattern: &str,
        pathspecs: &[&str],
    ) -> Result<Vec<String>, Error> {
        let tree = match rev {
            Rev::Commit(sha) => sha.as_str(),
            Rev::Index => "--cached",
            Rev::WorkTree => "--untracked",
        };
        self.git.grep_files(tree, pattern, pathspecs)
    }

    /// A path typed by the user (relative to the directory the repo was opened from, or
    /// absolute) as a path relative to the repo root, with `/` separators.
    pub fn path_in_repo(&self, path: &Path) -> Result<String, Error> {
        let outside = || Error::new(format!("`{}` is outside the repository", path.display()));
        let relative = if path.is_absolute() {
            match path.strip_prefix(self.git.root()) {
                Ok(relative) => relative.to_path_buf(),
                Err(_) => fs::canonicalize(path)
                    .ok()
                    .and_then(|real| {
                        real.strip_prefix(self.git.root())
                            .ok()
                            .map(Path::to_path_buf)
                    })
                    .ok_or_else(outside)?,
            }
        } else {
            Path::new(self.git.prefix()).join(path)
        };
        let mut parts: Vec<String> = Vec::new();
        for component in relative.components() {
            match component {
                Component::Normal(part) => parts.push(part.to_string_lossy().into_owned()),
                Component::CurDir => {}
                Component::ParentDir => {
                    parts.pop().ok_or_else(outside)?;
                }
                Component::RootDir | Component::Prefix(_) => return Err(outside()),
            }
        }
        Ok(parts.join("/"))
    }
}

fn analyze(git: &Git, mode: &Mode, classifier: &Classifier) -> Result<Analysis, Error> {
    match mode::resolve(git, mode)? {
        Resolved::PerCommit { base, head, label } => {
            let (steps, skipped_merges) = steps(git, &base, &head, classifier)?;
            Ok(Analysis {
                kind: ModeKind::PerCommit,
                label,
                net: None,
                steps,
                skipped_merges,
            })
        }
        Resolved::PrStyle { base, head, label } => {
            let merge_base = git.merge_base(&base, &head)?;
            let files = diff::classify(git.diff_trees(&merge_base, &head)?, classifier);
            let net = Comparison {
                before: Rev::Commit(merge_base),
                after: Rev::Commit(head.clone()),
                files,
            };
            let (steps, skipped_merges) = steps(git, &base, &head, classifier)?;
            Ok(Analysis {
                kind: ModeKind::PrStyle,
                label,
                net: Some(net),
                steps,
                skipped_merges,
            })
        }
        Resolved::Staged => {
            let before = git.head_or_empty_tree()?;
            let files = diff::classify(git.diff_staged(&before)?, classifier);
            Ok(uncommitted(ModeKind::Staged, before, Rev::Index, files))
        }
        Resolved::WorkTree => {
            let before = git.head_or_empty_tree()?;
            let files = diff::classify(git.diff_worktree(&before)?, classifier);
            Ok(uncommitted(
                ModeKind::WorkTree,
                before,
                Rev::WorkTree,
                files,
            ))
        }
    }
}

/// One comparison per commit in `base..head` (the commits `head` adds), oldest first.
/// Merge commits are skipped: the commits they bring in are walked one by one instead.
/// What a merge changes on its own (a conflict resolution) is only covered by PR-style's
/// net comparison; see "Merge commits" in `docs/architecture.md`, step 1.
fn steps(
    git: &Git,
    base: &str,
    head: &str,
    classifier: &Classifier,
) -> Result<(Vec<Step>, Vec<Commit>), Error> {
    let mut steps = Vec::new();
    let mut skipped_merges = Vec::new();
    for commit in git.commits(base, head)? {
        if commit.is_merge() {
            skipped_merges.push(commit);
            continue;
        }
        let before = match commit.parents.first() {
            Some(parent) => parent.clone(),
            None => git.empty_tree()?,
        };
        let files = diff::classify(git.diff_commit(&commit.sha)?, classifier);
        steps.push(Step {
            comparison: Comparison {
                before: Rev::Commit(before),
                after: Rev::Commit(commit.sha.clone()),
                files,
            },
            commit,
        });
    }
    Ok((steps, skipped_merges))
}

fn uncommitted(kind: ModeKind, before: String, after: Rev, files: Vec<FileChange>) -> Analysis {
    Analysis {
        kind,
        label: String::new(),
        net: Some(Comparison {
            before: Rev::Commit(before),
            after,
            files,
        }),
        steps: Vec::new(),
        skipped_merges: Vec::new(),
    }
}
