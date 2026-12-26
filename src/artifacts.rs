// Released under the MIT License.
// Copyright, 2026, by Samuel Williams.

//! Release artifacts: project-specific files built, signed, and verified from
//! a release commit and attached to its GitHub Release.
use bake::{Context, Error, Result, Value};
use serde_json::json;
use std::collections::BTreeSet;
use std::process::Output;

use crate::reconcile::first_parent_history;
use crate::releases::github::existing_release;
use crate::version_support::Version;
use crate::workflow::{append_github_output, previous_versions, release_trailer};

/// Render the release artifacts workflow for a branch, signing environment, and the secrets its sign step receives.
pub(crate) fn release_artifacts_workflow(
    branch: &str,
    environment: &str,
    secrets: &[String],
) -> Result<String> {
    crate::github::validate_branch(branch)?;
    crate::github::validate_environment(environment)?;
    let mut seen = BTreeSet::new();
    for secret in secrets {
        validate_secret_name(secret)?;
        if !seen.insert(secret) {
            return Err(Error::new(format!("secret {secret} is listed twice")));
        }
    }

    let mut secrets_env = String::new();
    if !secrets.is_empty() {
        secrets_env.push_str("        env:\n");
        for secret in secrets {
            secrets_env.push_str(&format!(
                "          RELEASE_SECRET_{secret}: ${{{{ secrets.{secret} }}}}\n"
            ));
        }
    }

    Ok(render(
        include_str!("release-artifacts.yml"),
        &[
            ("__BRANCH__", branch),
            ("__ENVIRONMENT__", environment),
            ("__SECRETS_ENV__", &secrets_env),
            ("__BAKE_VERSION__", crate::BAKE_LAUNCHER_VERSION),
        ],
    ))
}

/// Replace placeholders in one pass, so a value is never itself searched for placeholders.
pub(crate) fn render(template: &str, values: &[(&str, &str)]) -> String {
    let mut output = String::new();
    let mut rest = template;
    while let Some((index, key, value)) = values
        .iter()
        .filter_map(|(key, value)| rest.find(key).map(|index| (index, *key, *value)))
        .min_by_key(|(index, _, _)| *index)
    {
        output.push_str(&rest[..index]);
        output.push_str(value);
        rest = &rest[index + key.len()..];
    }
    output.push_str(rest);
    output
}

/// GitHub secret names contain letters, numbers, and underscores, do not start with a number or `GITHUB_`, and are case-insensitive; require the upper-case form so each secret has one spelling.
fn validate_secret_name(secret: &str) -> Result<()> {
    let valid = secret
        .bytes()
        .next()
        .is_some_and(|byte| byte.is_ascii_uppercase() || byte == b'_')
        && secret
            .bytes()
            .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b'_')
        && !secret.starts_with("GITHUB_");
    if valid {
        Ok(())
    } else {
        Err(Error::new(format!(
            "secret {secret:?} must be an upper-case GitHub secret name: letters, numbers, and underscores, not starting with a number or GITHUB_"
        )))
    }
}

/// Find the release commit whose artifacts to build, and check that it was released from the release branch.
///
/// Pass `--sha` with a pushed commit to use its `Release:` trailer, or `--tag` with an existing release tag. The tag must name a commit on `origin/BRANCH` whose trailer requests that tag and whose workspace version matches it. Run this from a checkout of the release branch with its full history and tags, never from the commit being checked. Writes the `release`, `tag`, `version`, and `sha` GitHub outputs.
#[bake::task(name = "cargo:release:artifacts:detect")]
pub fn detect(
    context: &mut Context,
    #[bake(default = "main")] branch: String,
    #[bake(default = "")] tag: String,
    #[bake(default = "")] sha: String,
) -> Result<Value> {
    crate::github::validate_branch(&branch)?;
    let (tag, pushed) = match (tag.is_empty(), sha.is_empty()) {
        (true, false) => {
            validate_commit_id(&sha)?;
            match release_trailer(context, &sha)? {
                Some(tag) => (tag, Some(sha)),
                None => return outputs(None),
            }
        }
        (false, true) => (tag, None),
        _ => return Err(Error::new("pass exactly one of --tag or --sha")),
    };
    let (tag, version, sha) = checked_release(context, &branch, tag, pushed)?;

    outputs(Some((&tag, &version, &sha)))
}

/// Find the releases on the branch whose GitHub Release has no artifacts yet, oldest first.
///
/// Walks the first-parent history of `--sha`, a pushed commit, back over the release commits with their own tag, newest first, and stops at the first release with any assets, whose commit has no `scripts/release-artifacts/build`, or whose tag has an earlier tag prefix, so releases made before the project built artifacts are left alone. A tag with no GitHub Release yet is passed over. Pass `--tag` instead to choose one existing release. Each release is checked as `cargo:release:artifacts:detect` checks it. Run this from a checkout of the release branch with its full history and tags, with `gh` able to read the repository's releases. Writes the `releases` GitHub output, a JSON list of each release's `tag`, `version`, and `sha`.
#[bake::task(name = "cargo:release:artifacts:pending")]
pub fn pending(
    context: &mut Context,
    #[bake(default = "main")] branch: String,
    #[bake(default = "")] tag: String,
    #[bake(default = "")] sha: String,
) -> Result<Value> {
    crate::github::validate_branch(&branch)?;
    let tags = match (tag.is_empty(), sha.is_empty()) {
        (true, false) => {
            validate_commit_id(&sha)?;
            lacking_artifacts(context, &sha)?
        }
        (false, true) => vec![tag],
        _ => return Err(Error::new("pass exactly one of --tag or --sha")),
    };
    let mut releases = Vec::new();
    for tag in tags {
        let (tag, version, sha) = checked_release(context, &branch, tag, None)?;
        releases.push(json!({"tag": tag, "version": version, "sha": sha}));
    }
    let releases = Value::Array(releases);
    append_github_output("releases", &releases.to_string())?;
    Ok(releases)
}

/// The release tags in the first-parent history of `sha` whose releases lack artifacts, oldest first, as `cargo:release:artifacts:pending` describes.
fn lacking_artifacts(context: &Context, sha: &str) -> Result<Vec<String>> {
    let mut lacking = Vec::new();
    for commit in first_parent_history(context, sha)? {
        let [tag] = commit.trailers.as_slice() else {
            continue;
        };
        if !commit.tags.contains(tag) {
            continue;
        }
        // A release under an earlier tag prefix predates these artifacts too.
        if tag_version(context, tag).is_err() {
            break;
        }
        let Some(release) = existing_release(context, tag)? else {
            continue;
        };
        let script = format!("{}:scripts/release-artifacts/build", commit.sha);
        let builds =
            git(context, &["cat-file", "-e", &script]).is_ok_and(|output| output.status.success());
        if !release.assets.is_empty() || !builds {
            break;
        }
        lacking.push(tag.clone());
    }
    lacking.reverse();
    Ok(lacking)
}

/// Check that `tag` names a release commit on the branch, and that `pushed`, when given, is that commit.
fn checked_release(
    context: &Context,
    branch: &str,
    tag: String,
    pushed: Option<String>,
) -> Result<(String, String, String)> {
    let version = tag_version(context, &tag)?;
    let tagged = tagged_commit(context, &tag)?
        .ok_or_else(|| Error::new(format!("release tag {tag} does not exist")))?;
    let sha = match pushed {
        Some(sha) if sha != tagged => {
            return Err(Error::new(format!(
                "release tag {tag} names {tagged}, not the published commit {sha}"
            )));
        }
        _ => tagged,
    };
    if release_trailer(context, &sha)?.as_deref() != Some(tag.as_str()) {
        return Err(Error::new(format!(
            "commit {sha} is not the release commit for {tag}: its message must end with a 'Release: {tag}' trailer"
        )));
    }
    require_on_branch(context, &sha, branch)?;
    let released = previous_versions(context, &sha)?;
    if released.as_deref() != Some(version.as_str()) {
        return Err(Error::new(format!(
            "the workspace version at {sha} is {}, not {version}",
            released.as_deref().unwrap_or("missing")
        )));
    }

    Ok((tag, version, sha))
}

fn outputs(release: Option<(&str, &str, &str)>) -> Result<Value> {
    let (tag, version, sha) = release.unwrap_or_default();
    let flag = if release.is_some() { "true" } else { "false" };
    for (name, value) in [
        ("release", flag),
        ("tag", tag),
        ("version", version),
        ("sha", sha),
    ] {
        append_github_output(name, value)?;
    }
    Ok(json!({"release": release.is_some(), "tag": tag, "version": version, "sha": sha}))
}

/// A full commit ID, as GitHub reports it, so that the checks name exactly one commit.
fn validate_commit_id(sha: &str) -> Result<()> {
    if matches!(sha.len(), 40 | 64)
        && sha
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        Ok(())
    } else {
        Err(Error::new(format!(
            "release commit {sha:?} must be a full lower-case commit ID"
        )))
    }
}

/// The version a release tag names, which also confines the tag to the configured prefix and a stable version.
fn tag_version(context: &Context, tag: &str) -> Result<String> {
    let prefix = crate::release_tag::tag_prefix(context)?;
    tag.strip_prefix(prefix.as_str())
        .filter(|version| Version::parse(version).is_ok())
        .map(str::to_owned)
        .ok_or_else(|| {
            Error::new(format!(
                "{tag:?} is not a release tag: expected {prefix:?} followed by a stable MAJOR.MINOR.PATCH version"
            ))
        })
}

fn tagged_commit(context: &Context, tag: &str) -> Result<Option<String>> {
    git(
        context,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("refs/tags/{tag}^{{commit}}"),
        ],
    )
    .and_then(|output| match output.status.code() {
        Some(0) => Ok(Some(
            String::from_utf8_lossy(&output.stdout).trim().to_owned(),
        )),
        Some(1) => Ok(None),
        _ => Err(Error::new(format!(
            "could not read release tag {tag}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ))),
    })
}

fn require_on_branch(context: &Context, sha: &str, branch: &str) -> Result<()> {
    git(
        context,
        &[
            "merge-base",
            "--is-ancestor",
            sha,
            &format!("refs/remotes/origin/{branch}"),
        ],
    )
    .and_then(|output| match output.status.code() {
        Some(0) => Ok(()),
        Some(1) => Err(Error::new(format!(
            "commit {sha} is not on {branch}, so it was not released from it"
        ))),
        _ => Err(Error::new(format!(
            "could not check that {sha} is on origin/{branch}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ))),
    })
}

pub(crate) fn git(context: &Context, arguments: &[&str]) -> Result<Output> {
    context
        .command("git")
        .args(arguments)
        .output()
        .map_err(|error| Error::new(format!("could not run git: {error}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{Environment, Project, workflow_steps};
    use std::fs;
    use std::process::Command;

    fn git_ok(project: &Project, arguments: &[&str]) -> String {
        let output = Command::new("git")
            .current_dir(project.root())
            .args(arguments)
            .output()
            .unwrap();
        assert!(output.status.success());
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    }

    fn commit(project: &Project, message: &str) -> String {
        git_ok(project, &["add", "-A"]);
        git_ok(
            project,
            &["commit", "--quiet", "--allow-empty", "-m", message],
        );
        git_ok(project, &["rev-parse", "HEAD"])
    }

    /// A repository whose `origin/main` holds a tagged `v1.2.3` release commit followed by an ordinary commit.
    struct Released {
        project: Project,
        release: String,
        later: String,
    }

    fn released(environment: &mut Environment) -> Released {
        let project = Project::new();
        project.single_package("fixture", "1.2.3");
        project.cargo_proxy(environment, None);
        git_ok(&project, &["init", "--quiet"]);
        git_ok(&project, &["config", "user.name", "Test User"]);
        git_ok(&project, &["config", "user.email", "test@example.com"]);
        let release = commit(&project, "Bump patch version.\n\nRelease: v1.2.3");
        git_ok(&project, &["tag", "-a", "v1.2.3", "-m", "Release v1.2.3"]);
        let later = commit(&project, "Change something.");
        let origin = project.root().join("origin.git");
        git_ok(
            &project,
            &["init", "--bare", "--quiet", origin.to_str().unwrap()],
        );
        git_ok(
            &project,
            &["remote", "add", "origin", origin.to_str().unwrap()],
        );
        git_ok(
            &project,
            &["push", "--quiet", "origin", "HEAD:refs/heads/main"],
        );
        git_ok(&project, &["fetch", "--quiet", "origin"]);
        environment.remove("GITHUB_OUTPUT");
        Released {
            project,
            release,
            later,
        }
    }

    fn run(project: &Project, branch: &str, tag: &str, sha: &str) -> Result<Value> {
        detect(
            &mut project.context(),
            branch.to_owned(),
            tag.to_owned(),
            sha.to_owned(),
        )
    }

    fn error(project: &Project, branch: &str, tag: &str, sha: &str) -> String {
        run(project, branch, tag, sha).unwrap_err().to_string()
    }

    #[test]
    fn renders_the_workflow_for_a_branch_environment_and_secrets() {
        let workflow = release_artifacts_workflow(
            "main",
            "android-release",
            &["KEYSTORE".to_owned(), "KEYSTORE_PASSWORD".to_owned()],
        )
        .unwrap();
        assert!(!workflow.contains("__"));
        assert!(workflow.contains("    branches: [main]\n"));
        assert!(workflow.contains("github.ref == 'refs/heads/main'"));
        assert!(workflow.contains("--branch main --tag"));
        assert!(workflow.contains("    environment: android-release\n"));
        assert!(workflow.contains(
            "        env:\n          RELEASE_SECRET_KEYSTORE: ${{ secrets.KEYSTORE }}\n          RELEASE_SECRET_KEYSTORE_PASSWORD: ${{ secrets.KEYSTORE_PASSWORD }}\n        run: |\n"
        ));
        // Only the sign step names secrets.
        assert_eq!(workflow.matches("${{ secrets.").count(), 2);
        assert!(workflow.contains("cargo bake --locked cargo:release:artifacts:pending"));
        assert!(!workflow.contains("git show"));
        assert_eq!(workflow.matches("ref: ${{ matrix.sha }}").count(), 2);
        assert_eq!(
            workflow
                .matches("include: ${{ fromJSON(needs.detect.outputs.releases) }}")
                .count(),
            3
        );
        assert_eq!(workflow.matches("      max-parallel: 1\n").count(), 3);
        assert!(
            workflow.contains("if: always()\n        run: rm -rf \"$RUNNER_TEMP/release-secrets\"")
        );
        assert!(workflow.contains("scripts/release-artifacts/build"));
        assert!(workflow.contains("scripts/release-artifacts/sign"));
        assert!(workflow.contains("scripts/release-artifacts/verify"));
        assert!(workflow.contains("gh release upload \"$RELEASE_TAG\" --"));
        assert!(!workflow.contains("--clobber\n"));

        let plain = release_artifacts_workflow("trunk", "release-artifacts", &[]).unwrap();
        assert!(!plain.contains("__"));
        assert!(!plain.contains("${{ secrets."));
        assert!(plain.contains(
            "      - name: Sign the release artifacts\n        timeout-minutes: 5\n        run: |\n"
        ));
        assert!(plain.contains("    branches: [trunk]\n"));
        assert!(plain.contains("    environment: release-artifacts\n"));
    }

    #[test]
    fn renders_every_step_with_a_timeout() {
        let workflow = release_artifacts_workflow("main", "release", &["KEY".to_owned()]).unwrap();
        let steps = workflow_steps(&workflow);

        assert_eq!(steps.len(), 18);
        for (step, next) in steps {
            let expected = if step == "      - name: Build the release artifacts" {
                "        timeout-minutes: 30"
            } else {
                "        timeout-minutes: 5"
            };
            assert_eq!(next, expected, "{step}");
        }
    }

    #[test]
    fn rejects_invalid_workflow_settings() {
        for (branch, environment, secrets, expected) in [
            ("feature/x", "release", vec![], "branch"),
            ("main", "bad environment", vec![], "environment"),
            ("main", "", vec![], "environment"),
            ("main", "release", vec![String::new()], "secret"),
            ("main", "release", vec!["lower".to_owned()], "secret"),
            ("main", "release", vec!["9KEY".to_owned()], "secret"),
            ("main", "release", vec!["A-KEY".to_owned()], "secret"),
            ("main", "release", vec!["GITHUB_TOKEN".to_owned()], "secret"),
            (
                "main",
                "release",
                vec!["KEY".to_owned(), "KEY".to_owned()],
                "listed twice",
            ),
        ] {
            assert!(
                release_artifacts_workflow(branch, environment, &secrets)
                    .unwrap_err()
                    .to_string()
                    .contains(expected),
                "{branch} {environment} {secrets:?}"
            );
        }
        assert!(release_artifacts_workflow("main", "release", &["_KEY_2".to_owned()]).is_ok());
    }

    #[test]
    fn renders_placeholders_in_one_pass() {
        assert_eq!(
            render("a __X__ b __Y__ c", &[("__X__", "__Y__"), ("__Y__", "y")]),
            "a __Y__ b y c"
        );
    }

    #[test]
    fn detects_a_release_from_its_published_commit_or_its_tag() {
        let mut environment = Environment::new();
        let fixture = released(&mut environment);
        let output = fixture.project.root().join("github-output");
        environment.set("GITHUB_OUTPUT", output.as_os_str());
        let expected =
            json!({"release": true, "tag": "v1.2.3", "version": "1.2.3", "sha": fixture.release});

        assert_eq!(
            run(&fixture.project, "main", "", &fixture.release).unwrap(),
            expected
        );
        assert_eq!(
            fs::read_to_string(&output).unwrap(),
            format!(
                "release=true\ntag=v1.2.3\nversion=1.2.3\nsha={}\n",
                fixture.release
            )
        );
        assert_eq!(
            run(&fixture.project, "main", "v1.2.3", "").unwrap(),
            expected
        );
    }

    #[test]
    fn skips_a_published_commit_without_a_release_trailer() {
        let mut environment = Environment::new();
        let fixture = released(&mut environment);
        let output = fixture.project.root().join("github-output");
        environment.set("GITHUB_OUTPUT", output.as_os_str());

        assert_eq!(
            run(&fixture.project, "main", "", &fixture.later).unwrap(),
            json!({"release": false, "tag": "", "version": "", "sha": ""})
        );
        assert_eq!(
            fs::read_to_string(&output).unwrap(),
            "release=false\ntag=\nversion=\nsha=\n"
        );
    }

    #[test]
    fn rejects_invalid_arguments() {
        let mut environment = Environment::new();
        let fixture = released(&mut environment);
        let project = &fixture.project;

        assert!(error(project, "feature/x", "v1.2.3", "").contains("branch"));
        assert!(error(project, "main", "", "").contains("exactly one"));
        assert!(error(project, "main", "v1.2.3", &fixture.release).contains("exactly one"));
        assert!(error(project, "main", "", "abc123").contains("full lower-case commit ID"));
        assert!(
            error(project, "main", "", &fixture.release.to_uppercase())
                .contains("full lower-case commit ID")
        );
        assert!(error(project, "main", "v1.2", "").contains("not a release tag"));
        assert!(error(project, "main", "release-1.2.3", "").contains("not a release tag"));
        assert!(error(project, "main", "v1.2.4", "").contains("v1.2.4 does not exist"));
        // A full commit ID that the repository does not have.
        assert!(
            error(project, "main", "", &"1".repeat(40)).contains("could not read release commit")
        );
    }

    #[test]
    fn rejects_releases_not_published_from_the_branch() {
        let mut environment = Environment::new();
        let fixture = released(&mut environment);
        let project = &fixture.project;

        // A tag on a commit that is not a release commit.
        git_ok(project, &["tag", "v1.2.4", &fixture.later]);
        assert!(
            error(project, "main", "v1.2.4", "").contains("is not the release commit for v1.2.4")
        );

        // A release commit and tag that never reached main.
        project.single_package("fixture", "1.2.5");
        let side = commit(project, "Bump patch version.\n\nRelease: v1.2.5");
        git_ok(project, &["tag", "v1.2.5", &side]);
        assert!(error(project, "main", "v1.2.5", "").contains("is not on main"));
        assert!(error(project, "main", "", &side).contains("is not on main"));
        assert!(error(project, "missing", "v1.2.3", "").contains("could not check"));

        // A published commit whose tag names another commit.
        project.single_package("fixture", "1.2.6");
        git_ok(project, &["tag", "v1.2.6", &side]);
        let moved = commit(project, "Bump patch version.\n\nRelease: v1.2.6");
        assert!(error(project, "main", "", &moved).contains(&format!("names {side}")));

        // A published commit whose tag was never created.
        project.single_package("fixture", "1.2.7");
        let untagged = commit(project, "Bump patch version.\n\nRelease: v1.2.7");
        assert!(error(project, "main", "", &untagged).contains("v1.2.7 does not exist"));

        // A release commit on main whose workspace version is not the tag's.
        let mismatched = commit(project, "Bump patch version.\n\nRelease: v1.2.8");
        git_ok(project, &["tag", "v1.2.8", &mismatched]);
        git_ok(
            project,
            &["push", "--quiet", "origin", "HEAD:refs/heads/main"],
        );
        git_ok(project, &["fetch", "--quiet", "origin"]);
        assert!(error(project, "main", "v1.2.8", "").contains("workspace version at"));
        assert!(error(project, "main", "v1.2.8", "").contains("is 1.2.7, not 1.2.8"));
    }

    #[test]
    fn reports_git_cargo_and_output_failures() {
        let mut environment = Environment::new();
        let fixture = released(&mut environment);
        let project = &fixture.project;

        let output_directory = project.root().join("output-directory");
        fs::create_dir(&output_directory).unwrap();
        environment.set("GITHUB_OUTPUT", output_directory.as_os_str());
        assert!(run(project, "main", "v1.2.3", "").is_err());
        environment.remove("GITHUB_OUTPUT");

        project.git_proxy(&mut environment, Some("show"));
        assert!(error(project, "main", "v1.2.3", "").contains("fake git failure"));
        environment.set("BAKE_TEST_GIT_FAILURE", "");

        environment.set("CARGO", project.root().join("missing-cargo").as_os_str());
        assert!(run(project, "main", "v1.2.3", "").is_err());

        let invalid_prefix = Project::new();
        invalid_prefix.write(
            "Cargo.toml",
            "[package]\nname = \"fixture\"\nversion = \"1.2.3\"\nedition = \"2024\"\n\n[package.metadata.bake.release]\ntag-prefix = \"-bad\"\n",
        );
        assert!(error(&invalid_prefix, "main", "-bad1.2.3", "").contains("release tag prefix"));

        let not_repository = Project::new();
        not_repository.single_package("fixture", "1.2.3");
        assert!(
            error(&not_repository, "main", "v1.2.3", "").contains("could not read release tag")
        );

        environment.set("PATH", not_repository.root().as_os_str());
        assert!(error(&not_repository, "main", "v1.2.3", "").contains("could not run git"));
    }

    mod pending {
        use super::super::pending;
        use crate::reconcile::tests::{change, commit, git, release, released, repository};
        use crate::test_support::{Environment, Project};
        use bake::Result;
        use serde_json::{Value, json};
        use std::fs;

        fn run(project: &Project, tag: &str, sha: &str) -> Result<Value> {
            pending(
                &mut project.context(),
                "main".to_owned(),
                tag.to_owned(),
                sha.to_owned(),
            )
        }

        /// Push `main` and fetch it back, as the workflow's checkout of the branch has it.
        fn push(project: &Project) -> String {
            git(project, &["push", "--quiet", "origin", "main"]);
            git(project, &["fetch", "--quiet", "origin"]);
            git(project, &["rev-parse", "main"])
        }

        fn entry(tag: &str, sha: &str) -> Value {
            json!({"tag": tag, "version": tag.trim_start_matches('v'), "sha": sha})
        }

        #[test]
        fn selects_the_releases_after_the_newest_with_artifacts_oldest_first() {
            let mut environment = Environment::new();
            let project = repository(&mut environment);
            project.write("scripts/release-artifacts/build", "#!/bin/sh\n");
            let first = release(&project, "0.1.0");
            released(&project, "0.1.0", &first, "{}");
            let second = release(&project, "0.2.0");
            released(&project, "0.2.0", &second, "");
            change(&project, "a");
            // Tagged, but its GitHub Release does not exist yet.
            let third = release(&project, "0.3.0");
            released(&project, "0.3.0", &third, "");
            fs::remove_file(project.root().join("gh/v0.3.0")).unwrap();
            let fourth = release(&project, "0.4.0");
            released(&project, "0.4.0", &fourth, "");
            let tip = change(&project, "b");
            push(&project);
            let output = project.root().join("github-output");
            environment.set("GITHUB_OUTPUT", &output);

            let releases = run(&project, "", &tip).unwrap();
            assert_eq!(
                releases,
                json!([entry("v0.2.0", &second), entry("v0.4.0", &fourth)])
            );
            assert_eq!(
                fs::read_to_string(&output).unwrap(),
                format!("releases={releases}\n")
            );

            // Attaching the newest one's artifacts leaves nothing older to build.
            project.write("gh/v0.4.0", "{}");
            assert_eq!(run(&project, "", &tip).unwrap(), json!([]));
            // A chosen tag is checked and built even with its artifacts.
            assert_eq!(
                run(&project, "v0.1.0", "").unwrap(),
                json!([entry("v0.1.0", &first)])
            );
        }

        #[test]
        fn leaves_releases_from_before_the_project_built_artifacts_alone() {
            let mut environment = Environment::new();
            let project = repository(&mut environment);
            let old = release(&project, "0.1.0");
            released(&project, "0.1.0", &old, "");
            project.write("scripts/release-artifacts/build", "#!/bin/sh\n");
            let new = release(&project, "0.2.0");
            released(&project, "0.2.0", &new, "");
            let tip = push(&project);
            environment.remove("GITHUB_OUTPUT");

            assert_eq!(
                run(&project, "", &tip).unwrap(),
                json!([entry("v0.2.0", &new)])
            );
            let none = repository(&mut environment);
            let tip = push(&none);
            assert_eq!(run(&none, "", &tip).unwrap(), json!([]));

            // A release under an earlier tag prefix predates the artifacts too.
            let renamed = repository(&mut environment);
            renamed.write("scripts/release-artifacts/build", "#!/bin/sh\n");
            let old = release(&renamed, "0.1.0");
            released(&renamed, "0.1.0", &old, "");
            renamed.write(
                "Cargo.toml",
                "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[package.metadata.bake.release]\ntag-prefix = \"fixture-v\"\n",
            );
            commit(&renamed, "Change the tag prefix.");
            let tip = push(&renamed);
            assert_eq!(run(&renamed, "", &tip).unwrap(), json!([]));
        }

        #[test]
        fn reports_invalid_arguments_and_github_and_git_failures() {
            let mut environment = Environment::new();
            let project = repository(&mut environment);
            project.write("scripts/release-artifacts/build", "#!/bin/sh\n");
            let first = release(&project, "0.1.0");
            released(&project, "0.1.0", &first, "");
            change(&project, "a");
            let tip = push(&project);
            environment.remove("GITHUB_OUTPUT");
            let error = |tag: &str, sha: &str| run(&project, tag, sha).unwrap_err().to_string();

            assert_eq!(error("", ""), "pass exactly one of --tag or --sha");
            assert_eq!(error("v0.1.0", &tip), "pass exactly one of --tag or --sha");
            // A chosen tag is checked as cargo:release:artifacts:detect checks it.
            assert!(run(&project, "v9.9.9", "").is_err());
            assert!(
                pending(
                    &mut project.context(),
                    "a/b".to_owned(),
                    String::new(),
                    tip.clone()
                )
                .is_err()
            );
            assert!(
                error("", &"0".repeat(40)).starts_with("git log failed: "),
                "{}",
                error("", &"0".repeat(40))
            );
            environment.set("GITHUB_OUTPUT", project.root());
            assert!(run(&project, "", &tip).is_err());
            environment.remove("GITHUB_OUTPUT");
            assert!(
                error("", "main").contains("commit"),
                "{}",
                error("", "main")
            );

            project.write("gh/v0.1.0", "not json");
            assert!(
                error("", &tip).starts_with("could not parse GitHub release: "),
                "{}",
                error("", &tip)
            );
            project.write("gh/fail-view", "");
            assert_eq!(
                error("", &tip),
                "could not inspect GitHub release \"v0.1.0\": fake gh failure"
            );
            fs::remove_file(project.root().join("gh/fail-view")).unwrap();
            project.write("gh/v0.1.0", "");

            // A tag on a commit that does not request it is not a release.
            git(&project, &["tag", "-d", "v0.1.0"]);
            git(&project, &["tag", "v0.1.0", &tip]);
            assert_eq!(run(&project, "", &tip).unwrap(), json!([]));
            // Without gh.
            let git_only = project.root().join("git-only");
            fs::create_dir(&git_only).unwrap();
            let real_git = std::env::split_paths(&environment.original("PATH").unwrap())
                .map(|directory| directory.join("git"))
                .find(|candidate| candidate.is_file())
                .unwrap();
            std::os::unix::fs::symlink(real_git, git_only.join("git")).unwrap();
            environment.set("PATH", &git_only);
            git(&project, &["tag", "-f", "v0.1.0", &first]);
            assert!(
                run(&project, "", &tip)
                    .unwrap_err()
                    .to_string()
                    .contains("No such file or directory"),
            );
            environment.set("PATH", "");
            assert!(
                run(&project, "", &tip)
                    .unwrap_err()
                    .to_string()
                    .starts_with("could not run git: "),
            );
        }
    }
}
