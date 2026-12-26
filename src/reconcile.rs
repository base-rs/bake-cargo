// Released under the MIT License.
// Copyright, 2026, by Samuel Williams.

//! Publishing every unreleased release commit on a branch.

use bake::{Context, Error, Result};
use std::collections::HashSet;
use std::fmt;

use crate::cargo_support::workspace_packages;
use crate::workflow::{
    Publication, append_github_output, previous_versions, publish_release, run_git,
    validate_release,
};

/// Publish every unreleased release commit on the branch, oldest first, each from its own commit.
///
/// Walks the first-parent history back from `--sha` to the newest release commit with its own tag, or to the root, including that commit when it has no GitHub Release yet, which finishes a run that stopped after pushing its tag. Each commit there with a `Release:` trailer is checked out and checked as `cargo:release:detect` checks it, apart from regenerating its notes, which its pull request and merge queue runs did, then published, tagged, and given its GitHub Release. A commit that fails the check fails the run, naming it, unless a later release commit passes and supersedes it; a commit for a version that an earlier commit already releases is skipped with a warning. Any other failure stops the run, so a later version is never published before an earlier one, and each step skips what is already done, so the next run resumes. With `--dry`, report the commits to release, unchecked, and write the `pending` and `has_packages` GitHub outputs, changing nothing.
#[bake::task(name = "cargo:release:reconcile", text)]
pub fn reconcile(
    context: &mut Context,
    #[bake(default = "HEAD")] sha: String,
    #[bake(default = false)] dry: bool,
) -> Result<Reconciliation> {
    let (candidates, mut released) = unreleased(context, &sha)?;
    if dry {
        let releases: Vec<_> = candidates
            .into_iter()
            .filter(|candidate| released.insert(candidate.tag.clone()))
            .collect();
        let has_packages = pending_uploads(context, &releases)?;
        let flag = |value: bool| if value { "true" } else { "false" };
        for (name, value) in [
            ("pending", flag(!releases.is_empty())),
            ("has_packages", flag(has_packages)),
        ] {
            append_github_output(name, value)?;
        }
        return Ok(Reconciliation {
            dry,
            releases,
            published: Vec::new(),
        });
    }

    let mut releases = Vec::new();
    let mut published = Vec::new();
    let mut problems = Vec::new();
    for candidate in candidates {
        if released.contains(&candidate.tag) {
            tracing::warn!(
                commit = %candidate.sha,
                tag = %candidate.tag,
                "An earlier commit already releases this version, so this commit is skipped"
            );
            continue;
        }
        run_git(
            context,
            &[
                "checkout".to_owned(),
                "--quiet".to_owned(),
                "--detach".to_owned(),
                candidate.sha.clone(),
            ],
        )?;
        let base = format!("{}^", candidate.sha);
        let version = match validate_release(context, &base, &candidate.sha, false) {
            Ok(version) => version.unwrap_or_default(),
            Err(error) => {
                problems.push(format!("release commit {}: {error}", candidate.sha));
                continue;
            }
        };
        for problem in problems.drain(..) {
            tracing::warn!(%problem, "A later release commit supersedes this commit");
        }
        let publication = publish_release(context, version, candidate.sha.clone(), false)
            .map_err(|error| {
                Error::new(format!(
                    "{error}; later releases wait for {} from {}, so re-run once that is fixed, or, if it can never be published, push its tag and create its GitHub Release by hand",
                    candidate.tag, candidate.sha
                ))
            })?;
        published.push(publication);
        released.insert(candidate.tag.clone());
        releases.push(candidate);
    }
    if !problems.is_empty() {
        return Err(Error::new(format!(
            "{}; prepare a new release, which supersedes {}",
            problems.join("; "),
            if problems.len() == 1 { "it" } else { "them" }
        )));
    }

    Ok(Reconciliation {
        dry,
        releases,
        published,
    })
}

/// A commit with a `Release:` trailer and the tag it requests.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct ReleaseCommit {
    /// The tag that the commit's `Release:` trailer requests.
    pub tag: String,
    /// The commit.
    pub sha: String,
}

/// What `cargo:release:reconcile` released, or with `--dry` would try to release.
#[derive(Debug, serde::Serialize)]
pub struct Reconciliation {
    /// Whether this is a preview, which changed nothing.
    pub dry: bool,
    /// The release commits, oldest first.
    pub releases: Vec<ReleaseCommit>,
    /// What publishing each release did, in the same order; empty for a preview.
    pub published: Vec<Publication>,
}

impl fmt::Display for Reconciliation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.releases.is_empty() {
            return write!(formatter, "Nothing to release.");
        }
        if self.dry {
            let tags: Vec<_> = self
                .releases
                .iter()
                .map(|release| format!("{} from {}", release.tag, release.sha))
                .collect();
            return write!(formatter, "Would release {}.", tags.join(", then "));
        }
        let reports: Vec<_> = self.published.iter().map(ToString::to_string).collect();
        write!(formatter, "{}", reports.join("\n\n"))
    }
}

/// Whether a package of the checked-out workspace lacks a release's version, as read at its commit, on crates.io.
fn pending_uploads(context: &Context, releases: &[ReleaseCommit]) -> Result<bool> {
    if releases.is_empty() {
        return Ok(false);
    }
    workspace_packages(context).and_then(|packages| {
        for release in releases {
            // A version that cannot be read here is checked at its commit; ask for the token.
            let Ok(Some(version)) = previous_versions(context, &release.sha) else {
                return Ok(true);
            };
            for package in &packages {
                if !crate::crates_io::version_is_published(&package.name, &version)? {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    })
}

/// The commits with a `Release:` trailer in the first-parent history of `sha` that may be unreleased, oldest first, and the tags of the older history, as `cargo:release:reconcile` describes.
fn unreleased(context: &Context, sha: &str) -> Result<(Vec<ReleaseCommit>, HashSet<String>)> {
    let history = first_parent_history(context, sha)?;
    let mut end = history.len();
    for (index, commit) in history.iter().enumerate() {
        let [trailer] = commit.trailers.as_slice() else {
            continue;
        };
        if !commit.tags.contains(trailer) {
            continue;
        }
        end = index;
        // A run stops after pushing a tag only when creating its GitHub Release failed.
        if crate::releases::github::existing_release(context, trailer)?.is_none() {
            end = index + 1;
        }
        break;
    }
    let (stretch, older) = history.split_at(end);
    let candidates = stretch
        .iter()
        .rev()
        .filter(|commit| !commit.trailers.is_empty())
        .map(|commit| ReleaseCommit {
            // Several trailers join into a name no tag has, which the check then rejects.
            tag: commit.trailers.join(", "),
            sha: commit.sha.clone(),
        })
        .collect();
    let released = older
        .iter()
        .flat_map(|commit| commit.tags.iter().cloned())
        .collect();
    Ok((candidates, released))
}

/// A commit in the first-parent history, with its tags and `Release:` trailers.
pub(crate) struct Commit {
    pub(crate) sha: String,
    pub(crate) tags: Vec<String>,
    pub(crate) trailers: Vec<String>,
}

/// The first-parent history of `sha`, newest first.
pub(crate) fn first_parent_history(context: &Context, sha: &str) -> Result<Vec<Commit>> {
    if sha.is_empty() || sha.chars().any(char::is_control) {
        return Err(Error::new("release commit must be a nonempty Git revision"));
    }
    // Each NUL-separated record is the commit ID, its decorations, and one line per `Release:`
    // trailer, separated by US characters, so no trailer and an empty trailer stay distinct.
    crate::artifacts::git(
        context,
        &[
            "log",
            "-z",
            "--first-parent",
            "--decorate-refs=refs/tags/",
            "--format=format:%H%x1f%D%x1f%(trailers:key=Release,valueonly,unfold)",
            "--end-of-options",
            &format!("{sha}^{{commit}}"),
            "--",
        ],
    )
    .and_then(|output| {
        if !output.status.success() {
            return Err(Error::new(format!(
                "git log failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
        let output = String::from_utf8_lossy(&output.stdout);
        Ok(output
            .split('\0')
            .map(|record| {
                let mut fields = record.splitn(3, '\x1f');
                let sha = fields.next().unwrap_or_default().to_owned();
                let tags = fields
                    .next()
                    .unwrap_or_default()
                    .split(", ")
                    .filter_map(|decoration| decoration.strip_prefix("tag: "))
                    .map(str::to_owned)
                    .collect();
                let trailers = fields
                    .next()
                    .unwrap_or_default()
                    .lines()
                    .map(str::to_owned)
                    .collect();
                Commit {
                    sha,
                    tags,
                    trailers,
                }
            })
            .collect())
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::test_support::{Environment, Project, shell_quote};
    use std::fs;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::path::PathBuf;
    use std::process::Command;

    /// A repository on `main` with a bare `origin`, and fakes that keep their state in the project: `cargo publish` records the checked-out version in `published`, which the fake crates.io reports, and `gh release` keeps each release's assets in `gh/TAG`, refusing to create one whose tag is not on `origin`.
    pub(crate) fn repository(environment: &mut Environment) -> Project {
        let project = Project::new();
        project.write(
            ".gitignore",
            "/bin/\n/gh/\n/origin.git/\n/target/\n/Cargo.lock\n/published\n/*.log\n/github-output\n",
        );
        project.single_package("fixture", "0.1.0");
        project.write("releases.md", "# Releases\n");
        project.write("published", "");
        fs::create_dir(project.root().join("gh")).unwrap();
        let root = project.root();
        let origin = root.join("origin.git");
        git(&project, &["init", "--quiet", "--initial-branch", "main"]);
        git(&project, &["config", "user.name", "Test User"]);
        git(&project, &["config", "user.email", "test@example.com"]);
        git(
            &project,
            &["init", "--quiet", "--bare", origin.to_str().unwrap()],
        );
        git(
            &project,
            &["remote", "add", "origin", origin.to_str().unwrap()],
        );
        commit(&project, "Start the project.");

        let cargo = environment
            .original("CARGO")
            .map(PathBuf::from)
            .expect("cargo test sets CARGO");
        let quote = |path: &str| shell_quote(&root.join(path));
        project.executable(
            "cargo",
            &format!(
                "#!/bin/sh\nif [ \"$1\" = metadata ]; then exec {cargo} \"$@\"; fi\nversion=$(sed -n 's/^version = \"\\(.*\\)\"$/\\1/p' Cargo.toml)\nif [ \"$1\" = publish ] && [ \"$version\" = \"$BAKE_TEST_PUBLISH_FAILURE\" ]; then echo 'fake publish failure' >&2; exit 7; fi\nif [ \"$1\" = publish ]; then echo \"$version\" >> {published}; fi\n",
                cargo = shell_quote(&cargo),
                published = quote("published"),
            ),
        );
        project.executable(
            "gh",
            &format!(
                "#!/bin/sh\nstate={state}\ncase \"$1 $2\" in\n'release view')\n  if [ -f \"$state/fail-view\" ]; then echo 'fake gh failure' >&2; exit 1; fi\n  if [ -f \"$state/$3\" ]; then printf '{{\"tagName\":\"%s\",\"name\":\"%s\",\"body\":\"\",\"isDraft\":false,\"url\":\"u\",\"assets\":[%s]}}\\n' \"$3\" \"$3\" \"$(cat \"$state/$3\")\"; exit 0; fi\n  echo 'release not found' >&2; exit 1;;\n'release create'|'release edit')\n  cat > /dev/null\n  if [ -f \"$state/fail-$3\" ]; then echo 'fake gh failure' >&2; exit 1; fi\n  git --git-dir={origin} rev-parse --verify --quiet \"refs/tags/$3\" > /dev/null || {{ echo 'tag not pushed' >&2; exit 1; }}\n  : > \"$state/$3\"; echo \"https://github.com/socketry/fixture/releases/tag/$3\";;\n*) echo unexpected-gh-command >&2; exit 1;;\nesac\n",
                state = quote("gh"),
                origin = shell_quote(&origin),
            ),
        );
        environment.set("CARGO", root.join("bin/cargo"));
        environment.prepend_path(&root.join("bin"));
        environment.set("BAKE_TEST_CRATES_IO_API", crates_io(root.join("published")));
        for name in [
            "GITHUB_OUTPUT",
            "GITHUB_ACTIONS",
            "GH_TOKEN",
            "BAKE_TEST_PUBLISH_FAILURE",
        ] {
            environment.remove(name);
        }
        project
    }

    /// A crates.io API that lists the versions in `published` for any crate.
    fn crates_io(published: PathBuf) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut request = Vec::new();
                let mut buffer = [0; 1024];
                while !request.windows(4).any(|bytes| bytes == b"\r\n\r\n") {
                    let count = stream.read(&mut buffer).unwrap();
                    request.extend_from_slice(&buffer[..count]);
                }
                let versions: Vec<_> = fs::read_to_string(&published)
                    .unwrap()
                    .lines()
                    .map(|version| format!("{{\"num\":\"{version}\"}}"))
                    .collect();
                let body = format!("{{\"versions\":[{}]}}", versions.join(","));
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });
        format!("http://{address}")
    }

    pub(crate) fn git(project: &Project, arguments: &[&str]) -> String {
        let output = Command::new("git")
            .current_dir(project.root())
            .args(arguments)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {arguments:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    }

    pub(crate) fn commit(project: &Project, message: &str) -> String {
        git(project, &["add", "-A"]);
        git(
            project,
            &["commit", "--quiet", "--allow-empty", "-m", message],
        );
        git(project, &["rev-parse", "HEAD"])
    }

    /// Commit a change that requests no release.
    pub(crate) fn change(project: &Project, name: &str) -> String {
        project.write(name, name);
        commit(project, &format!("Change {name}."))
    }

    /// Commit `version` with its release notes and a `Release:` trailer for `trailer`.
    pub(crate) fn release_as(project: &Project, version: &str, trailer: &str) -> String {
        project.single_package("fixture", version);
        let notes = fs::read_to_string(project.root().join("releases.md")).unwrap();
        project.write(
            "releases.md",
            &notes.replacen(
                "# Releases\n",
                &format!("# Releases\n\n## v{version}\n\nNotes for {version}.\n"),
                1,
            ),
        );
        commit(
            project,
            &format!("Release v{version}.\n\nRelease: {trailer}"),
        )
    }

    pub(crate) fn release(project: &Project, version: &str) -> String {
        release_as(project, version, &format!("v{version}"))
    }

    /// Record `sha` as fully released as `v{version}`, with a GitHub Release that has `assets`.
    pub(crate) fn released(project: &Project, version: &str, sha: &str, assets: &str) {
        let tag = format!("v{version}");
        git(
            project,
            &["tag", "-a", &tag, sha, "-m", &format!("Release {tag}")],
        );
        git(
            project,
            &["push", "--quiet", "origin", &format!("refs/tags/{tag}")],
        );
        let published = project.root().join("published");
        let mut versions = fs::read_to_string(&published).unwrap();
        versions.push_str(&format!("{version}\n"));
        fs::write(published, versions).unwrap();
        project.write(format!("gh/{tag}"), assets);
    }

    fn run(project: &Project, dry: bool) -> Result<Reconciliation> {
        reconcile(&mut project.context(), "main".to_owned(), dry)
    }

    fn tags(releases: &[ReleaseCommit]) -> Vec<(&str, &str)> {
        releases
            .iter()
            .map(|release| (release.tag.as_str(), release.sha.as_str()))
            .collect()
    }

    fn published(project: &Project) -> String {
        fs::read_to_string(project.root().join("published")).unwrap()
    }

    /// The commit that `tag` names on `origin`, if it is there.
    fn origin_tag(project: &Project, tag: &str) -> Option<String> {
        let output = Command::new("git")
            .current_dir(project.root())
            .args([
                "--git-dir",
                "origin.git",
                "rev-parse",
                "--verify",
                "--quiet",
            ])
            .arg(format!("refs/tags/{tag}^{{commit}}"))
            .output()
            .unwrap();
        output
            .status
            .success()
            .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
    }

    fn has_github_release(project: &Project, tag: &str) -> bool {
        project.root().join("gh").join(tag).exists()
    }

    #[test]
    fn finds_nothing_without_release_commits_or_tags() {
        let mut environment = Environment::new();
        let project = repository(&mut environment);
        change(&project, "a");
        let output = project.root().join("github-output");
        environment.set("GITHUB_OUTPUT", &output);

        let plan = run(&project, true).unwrap();
        assert!(plan.releases.is_empty());
        assert_eq!(plan.to_string(), "Nothing to release.");
        assert_eq!(
            fs::read_to_string(&output).unwrap(),
            "pending=false\nhas_packages=false\n"
        );
        environment.remove("GITHUB_OUTPUT");
        let result = run(&project, false).unwrap();
        assert!(result.published.is_empty());
        assert_eq!(published(&project), "");
    }

    #[test]
    fn releases_a_release_commit_at_the_tip() {
        let mut environment = Environment::new();
        let project = repository(&mut environment);
        let first = release(&project, "0.1.0");
        released(&project, "0.1.0", &first, "{}");
        change(&project, "a");
        let tip = release(&project, "0.2.0");
        let output = project.root().join("github-output");
        environment.set("GITHUB_OUTPUT", &output);

        let plan = run(&project, true).unwrap();
        assert_eq!(tags(&plan.releases), [("v0.2.0", tip.as_str())]);
        assert_eq!(
            plan.to_string(),
            format!("Would release v0.2.0 from {tip}.")
        );
        assert_eq!(
            fs::read_to_string(&output).unwrap(),
            "pending=true\nhas_packages=true\n"
        );
        assert_eq!(published(&project), "0.1.0\n");
        assert_eq!(origin_tag(&project, "v0.2.0"), None);

        environment.remove("GITHUB_OUTPUT");
        let result = run(&project, false).unwrap();
        assert_eq!(published(&project), "0.1.0\n0.2.0\n");
        assert_eq!(origin_tag(&project, "v0.2.0"), Some(tip));
        assert!(has_github_release(&project, "v0.2.0"));
        assert!(
            result.to_string().starts_with(
                "Released v0.2.0: https://github.com/socketry/fixture/releases/tag/v0.2.0\n"
            ),
            "{result}"
        );

        // Everything is released, so another run has nothing to do.
        assert!(run(&project, false).unwrap().releases.is_empty());
    }

    #[test]
    fn releases_a_release_commit_from_before_the_tip_from_its_own_commit() {
        let mut environment = Environment::new();
        let project = repository(&mut environment);
        let release = release(&project, "0.1.0");
        change(&project, "a");
        project.single_package("fixture", "0.1.1-dev");
        commit(&project, "Start the next version.");

        run(&project, false).unwrap();
        // The fake cargo records the version it found checked out.
        assert_eq!(published(&project), "0.1.0\n");
        assert_eq!(origin_tag(&project, "v0.1.0"), Some(release.clone()));
        assert!(has_github_release(&project, "v0.1.0"));
        assert_eq!(git(&project, &["rev-parse", "HEAD"]), release);
    }

    #[test]
    fn releases_two_versions_oldest_first() {
        let mut environment = Environment::new();
        let project = repository(&mut environment);
        let first = release(&project, "0.1.0");
        change(&project, "a");
        let second = release(&project, "0.2.0");
        change(&project, "b");

        let plan = run(&project, true).unwrap();
        assert_eq!(
            plan.to_string(),
            format!("Would release v0.1.0 from {first}, then v0.2.0 from {second}.")
        );
        let result = run(&project, false).unwrap();
        assert_eq!(published(&project), "0.1.0\n0.2.0\n");
        assert_eq!(origin_tag(&project, "v0.1.0"), Some(first));
        assert_eq!(origin_tag(&project, "v0.2.0"), Some(second));
        let report = result.to_string();
        assert!(report.contains("Released v0.1.0"), "{report}");
        assert!(
            report.find("Released v0.1.0") < report.find("\n\nReleased v0.2.0"),
            "{report}"
        );
    }

    #[test]
    fn stops_at_a_failed_publish_and_resumes_on_the_next_run() {
        let mut environment = Environment::new();
        let project = repository(&mut environment);
        let first = release(&project, "0.1.0");
        let second = release(&project, "0.2.0");
        environment.set("BAKE_TEST_PUBLISH_FAILURE", "0.1.0");

        let error = run(&project, false).unwrap_err().to_string();
        assert!(
            error.starts_with("cargo publish --workspace --locked failed"),
            "{error}"
        );
        assert!(
            error.contains(&format!(
                "; later releases wait for v0.1.0 from {first}, so re-run once that is fixed"
            )),
            "{error}"
        );
        assert_eq!(published(&project), "");
        assert_eq!(origin_tag(&project, "v0.1.0"), None);
        assert_eq!(origin_tag(&project, "v0.2.0"), None);

        environment.remove("BAKE_TEST_PUBLISH_FAILURE");
        git(&project, &["checkout", "--quiet", "main"]);
        run(&project, false).unwrap();
        assert_eq!(published(&project), "0.1.0\n0.2.0\n");
        assert_eq!(origin_tag(&project, "v0.1.0"), Some(first));
        assert_eq!(origin_tag(&project, "v0.2.0"), Some(second));
    }

    #[test]
    fn finishes_a_release_whose_github_release_failed_after_its_tag_was_pushed() {
        let mut environment = Environment::new();
        let project = repository(&mut environment);
        let first = release(&project, "0.1.0");
        let second = release(&project, "0.2.0");
        project.write("gh/fail-v0.1.0", "");

        let error = run(&project, false).unwrap_err().to_string();
        assert!(error.contains("fake gh failure"), "{error}");
        assert_eq!(published(&project), "0.1.0\n");
        assert_eq!(origin_tag(&project, "v0.1.0"), Some(first.clone()));
        assert_eq!(origin_tag(&project, "v0.2.0"), None);

        // The tag is fetched, as a fresh checkout would have it, and now marks the newest release.
        fs::remove_file(project.root().join("gh/fail-v0.1.0")).unwrap();
        git(&project, &["checkout", "--quiet", "main"]);
        git(&project, &["fetch", "--quiet", "--tags", "origin"]);
        let plan = run(&project, true).unwrap();
        assert_eq!(
            tags(&plan.releases),
            [("v0.1.0", first.as_str()), ("v0.2.0", second.as_str())]
        );
        run(&project, false).unwrap();
        // 0.1.0 is not published again.
        assert_eq!(published(&project), "0.1.0\n0.2.0\n");
        assert!(has_github_release(&project, "v0.1.0"));
        assert_eq!(origin_tag(&project, "v0.2.0"), Some(second.clone()));
        assert!(run(&project, true).unwrap().releases.is_empty());

        // With every version on crates.io, the publish job needs no crates.io token.
        fs::remove_file(project.root().join("gh/v0.2.0")).unwrap();
        git(&project, &["checkout", "--quiet", "main"]);
        let output = project.root().join("github-output");
        environment.set("GITHUB_OUTPUT", &output);
        let plan = run(&project, true).unwrap();
        assert_eq!(tags(&plan.releases), [("v0.2.0", second.as_str())]);
        assert_eq!(
            fs::read_to_string(&output).unwrap(),
            "pending=true\nhas_packages=false\n"
        );
        project.write("gh/fail-view", "");
        let error = run(&project, true).unwrap_err().to_string();
        assert_eq!(
            error,
            "could not inspect GitHub release \"v0.2.0\": fake gh failure"
        );
    }

    #[test]
    fn skips_a_second_commit_for_the_same_version() {
        let mut environment = Environment::new();
        let project = repository(&mut environment);
        let first = release(&project, "0.1.0");
        change(&project, "a");
        commit(&project, "Release v0.1.0 again.\n\nRelease: v0.1.0");

        let plan = run(&project, true).unwrap();
        assert_eq!(tags(&plan.releases), [("v0.1.0", first.as_str())]);
        run(&project, false).unwrap();
        assert_eq!(published(&project), "0.1.0\n");
        assert_eq!(origin_tag(&project, "v0.1.0"), Some(first.clone()));

        // Once the first is tagged, the second is all that is left, and it is still skipped.
        commit(&project, "Release v0.1.0 once more.\n\nRelease: v0.1.0");
        assert!(run(&project, true).unwrap().releases.is_empty());
        run(&project, false).unwrap();
        assert_eq!(published(&project), "0.1.0\n");
        assert_eq!(origin_tag(&project, "v0.1.0"), Some(first));
    }

    #[test]
    fn rejects_a_trailer_for_another_version_naming_the_commit() {
        let mut environment = Environment::new();
        let project = repository(&mut environment);
        let wrong = release_as(&project, "0.1.0", "v0.2.0");
        change(&project, "a");

        // Commits are checked when they are published, so the preview lists it.
        let plan = run(&project, true).unwrap();
        assert_eq!(tags(&plan.releases), [("v0.2.0", wrong.as_str())]);
        let error = run(&project, false).unwrap_err().to_string();
        assert_eq!(
            error,
            format!(
                "release commit {wrong}: Release trailer must be 'Release: v0.1.0' to match the workspace version; found \"v0.2.0\"; prepare a new release, which supersedes it"
            )
        );
        assert_eq!(published(&project), "");
    }

    #[test]
    fn a_later_release_supersedes_one_that_fails_its_checks() {
        let mut environment = Environment::new();
        let project = repository(&mut environment);
        let twice = commit(
            &project,
            "Release twice.\n\nRelease: v0.1.0\nRelease: v0.1.0",
        );
        let error = run(&project, false).unwrap_err().to_string();
        assert!(
            error.starts_with(&format!(
                "release commit {twice}: release commit must contain exactly one Release trailer"
            )),
            "{error}"
        );
        // A commit without notes for its version fails too.
        git(&project, &["checkout", "--quiet", "main"]);
        commit(&project, "Release v0.1.0 without notes.\n\nRelease: v0.1.0");
        let error = run(&project, false).unwrap_err().to_string();
        assert!(
            error.starts_with(&format!("release commit {twice}: ")),
            "{error}"
        );
        assert!(
            error.ends_with("heading; prepare a new release, which supersedes them"),
            "{error}"
        );

        // A commit for the same version that passes supersedes both, as does a later version.
        git(&project, &["checkout", "--quiet", "main"]);
        let fixed = release(&project, "0.1.0");
        let later = release(&project, "0.2.0");
        let result = run(&project, false).unwrap();
        assert_eq!(
            tags(&result.releases),
            [("v0.1.0", fixed.as_str()), ("v0.2.0", later.as_str())]
        );
        assert_eq!(published(&project), "0.1.0\n0.2.0\n");
        assert_eq!(origin_tag(&project, "v0.1.0"), Some(fixed));
    }

    #[test]
    fn refuses_a_release_whose_tag_names_another_commit() {
        let mut environment = Environment::new();
        let project = repository(&mut environment);
        let release = release(&project, "0.1.0");
        let tip = change(&project, "a");
        // A tag pushed by hand on the wrong commit does not hide the release.
        git(
            &project,
            &["tag", "-a", "v0.1.0", &tip, "-m", "Release v0.1.0"],
        );
        let error = run(&project, false).unwrap_err().to_string();
        assert_eq!(
            error,
            format!(
                "release commit {release}: tag v0.1.0 already exists at a different commit; prepare a new release, which supersedes it"
            )
        );
        assert_eq!(published(&project), "");
    }

    #[test]
    fn checks_each_release_against_its_own_workspace() {
        let mut environment = Environment::new();
        let project = repository(&mut environment);
        let first = release(&project, "0.1.0");
        released(&project, "0.1.0", &first, "{}");
        // The tag prefix changes for the next release, which is checked with its own.
        project.write(
            "Cargo.toml",
            "[package]\nname = \"fixture\"\nversion = \"0.2.0\"\nedition = \"2024\"\n\n[package.metadata.bake.release]\ntag-prefix = \"fixture-v\"\n",
        );
        let notes = fs::read_to_string(project.root().join("releases.md")).unwrap();
        project.write(
            "releases.md",
            &notes.replacen(
                "# Releases\n",
                "# Releases\n\n## fixture-v0.2.0\n\nNotes.\n",
                1,
            ),
        );
        let second = commit(
            &project,
            "Release fixture-v0.2.0.\n\nRelease: fixture-v0.2.0",
        );
        // The package is renamed after the release, which is published under its old name.
        project.single_package("renamed", "0.3.0-dev");
        commit(&project, "Rename the package.");

        let output = project.root().join("github-output");
        environment.set("GITHUB_OUTPUT", &output);
        let plan = run(&project, true).unwrap();
        assert_eq!(tags(&plan.releases), [("fixture-v0.2.0", second.as_str())]);
        assert_eq!(
            fs::read_to_string(&output).unwrap(),
            "pending=true\nhas_packages=true\n"
        );
        environment.remove("GITHUB_OUTPUT");
        run(&project, false).unwrap();
        assert_eq!(published(&project), "0.1.0\n0.2.0\n");
        assert_eq!(origin_tag(&project, "fixture-v0.2.0"), Some(second));
    }

    #[test]
    fn reports_crates_io_output_and_manifest_failures() {
        let mut environment = Environment::new();
        let project = repository(&mut environment);
        release(&project, "0.1.0");
        environment.set("GITHUB_OUTPUT", project.root());
        assert!(run(&project, true).is_err());
        environment.remove("GITHUB_OUTPUT");
        environment.set("BAKE_TEST_CRATES_IO_API", "http://127.0.0.1:1");
        let error = run(&project, true).unwrap_err().to_string();
        assert!(
            error.starts_with("could not inspect published crate versions: "),
            "{error}"
        );

        // The preview asks for a crates.io token when it cannot read a release's version.
        let project = repository(&mut environment);
        fs::remove_file(project.root().join("Cargo.toml")).unwrap();
        commit(&project, "Release nothing.\n\nRelease: v0.1.0");
        project.single_package("fixture", "0.1.0");
        commit(&project, "Restore the manifest.");
        let output = project.root().join("github-output");
        environment.set("GITHUB_OUTPUT", &output);
        run(&project, true).unwrap();
        assert_eq!(
            fs::read_to_string(&output).unwrap(),
            "pending=true\nhas_packages=true\n"
        );
        environment.remove("GITHUB_OUTPUT");

        // Nor when its manifest cannot be read here; checking it at its commit fails it instead.
        let project = repository(&mut environment);
        project.write("Cargo.toml", "not toml [");
        let broken = commit(&project, "Release v0.1.0 broken.\n\nRelease: v0.1.0");
        project.single_package("fixture", "0.1.0");
        commit(&project, "Fix the manifest.");
        environment.set("GITHUB_OUTPUT", &output);
        fs::write(&output, "").unwrap();
        run(&project, true).unwrap();
        assert_eq!(
            fs::read_to_string(&output).unwrap(),
            "pending=true\nhas_packages=true\n"
        );
        environment.remove("GITHUB_OUTPUT");
        let error = run(&project, false).unwrap_err().to_string();
        assert!(
            error.starts_with(&format!("release commit {broken}: ")),
            "{error}"
        );
    }

    #[test]
    fn checks_a_commit_with_several_trailers_even_when_one_is_released() {
        let mut environment = Environment::new();
        let project = repository(&mut environment);
        let first = release(&project, "0.1.0");
        released(&project, "0.1.0", &first, "{}");
        let twice = commit(
            &project,
            "Release twice.\n\nRelease: v0.1.0\nRelease: v0.2.0",
        );
        let error = run(&project, false).unwrap_err().to_string();
        assert!(
            error.starts_with(&format!(
                "release commit {twice}: release commit must contain exactly one Release trailer"
            )),
            "{error}"
        );
    }

    #[test]
    fn skips_a_version_tagged_earlier_and_reports_a_failed_checkout() {
        let mut environment = Environment::new();
        let project = repository(&mut environment);
        let first = release(&project, "0.1.0");
        released(&project, "0.1.0", &first, "{}");
        commit(&project, "Release v0.1.0 again.\n\nRelease: v0.1.0");
        let second = release(&project, "0.2.0");
        let plan = run(&project, true).unwrap();
        assert_eq!(tags(&plan.releases), [("v0.2.0", second.as_str())]);
        project.git_proxy(&mut environment, Some("checkout"));
        let error = run(&project, false).unwrap_err().to_string();
        assert!(
            error.starts_with("git checkout --quiet --detach"),
            "{error}"
        );
        assert_eq!(published(&project), "0.1.0\n");
    }

    #[test]
    fn reports_git_failures() {
        let mut environment = Environment::new();
        let project = repository(&mut environment);
        let error = reconcile(&mut project.context(), "missing".to_owned(), true)
            .unwrap_err()
            .to_string();
        assert!(error.starts_with("git log failed: "), "{error}");
        let error = reconcile(&mut project.context(), String::new(), true)
            .unwrap_err()
            .to_string();
        assert_eq!(error, "release commit must be a nonempty Git revision");
    }
}
