// Released under the MIT License.
// Copyright, 2026, by Samuel Williams.

//! Release artifacts: project-specific files built, signed, and verified from
//! a release commit and attached to its GitHub Release.
use bake::{Context, Error, Result, Value};
use serde_json::json;
use std::collections::BTreeSet;

use crate::version_support::Version;
use crate::workflow::{
    append_github_output, release_commit_version, require_first_parent, tagged_commit,
    validate_commit_id,
};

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
/// Pass `--sha` with the commit that the publish workflow released, or `--tag` with an existing release tag. The commit must raise the workspace version to the tag's version, be on the first-parent history of `origin/BRANCH`, and be the commit its release tag names. Run this from a checkout of the release branch with its full history and tags, never from the commit being checked. Writes the `release`, `tag`, `version`, and `sha` GitHub outputs.
#[bake::task(name = "cargo:release:artifacts:detect")]
pub fn detect(
    context: &mut Context,
    #[bake(default = "main")] branch: String,
    #[bake(default = "")] tag: String,
    #[bake(default = "")] sha: String,
) -> Result<Value> {
    crate::github::validate_branch(&branch)?;
    let sha = match (tag.is_empty(), sha.is_empty()) {
        (true, false) => {
            validate_commit_id(&sha)?;
            sha
        }
        (false, true) => {
            tag_version(context, &tag)?;
            tagged_commit(context, &tag)?
                .ok_or_else(|| Error::new(format!("release tag {tag} does not exist")))?
        }
        _ => return Err(Error::new("pass exactly one of --tag or --sha")),
    };

    let version = release_commit_version(context, &sha)?
        .ok_or_else(|| {
            Error::new(format!(
                "commit {sha} does not raise the workspace version, so it is not a release commit"
            ))
        })?
        .to_string();
    let released = crate::release_tag(context, &version)?;
    if !tag.is_empty() && tag != released {
        return Err(Error::new(format!(
            "release tag {tag} names {sha}, which releases {released}"
        )));
    }
    match tagged_commit(context, &released)? {
        Some(tagged) if tagged == sha => {}
        Some(tagged) => {
            return Err(Error::new(format!(
                "release tag {released} names {tagged}, not the released commit {sha}"
            )));
        }
        None => {
            return Err(Error::new(format!("release tag {released} does not exist")));
        }
    }
    require_first_parent(
        context,
        &sha,
        &format!("refs/remotes/origin/{branch}"),
        &branch,
    )?;

    outputs(&released, &version, &sha)
}

fn outputs(tag: &str, version: &str, sha: &str) -> Result<Value> {
    for (name, value) in [
        ("release", "true"),
        ("tag", tag),
        ("version", version),
        ("sha", sha),
    ] {
        append_github_output(name, value)?;
    }
    Ok(json!({"release": true, "tag": tag, "version": version, "sha": sha}))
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
        assert!(
            output.status.success(),
            "git {arguments:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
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

    /// A repository whose `origin/main` holds a tagged `v1.2.3` release commit, which raises the version from 1.2.2, followed by an ordinary commit.
    struct Released {
        project: Project,
        release: String,
        later: String,
    }

    fn released(environment: &mut Environment) -> Released {
        let project = Project::new();
        project.single_package("fixture", "1.2.2");
        project.cargo_proxy(environment, None);
        project.write(".gitignore", "/bin/\n/cargo-arguments.log\n/origin.git/\n");
        git_ok(&project, &["init", "--quiet"]);
        git_ok(&project, &["config", "user.name", "Test User"]);
        git_ok(&project, &["config", "user.email", "test@example.com"]);
        commit(&project, "Start the project.");
        project.single_package("fixture", "1.2.3");
        let release = commit(&project, "Bump patch version.");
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
        push_main(&project);
        environment.remove("GITHUB_OUTPUT");
        Released {
            project,
            release,
            later,
        }
    }

    fn push_main(project: &Project) {
        git_ok(
            project,
            &["push", "--quiet", "origin", "HEAD:refs/heads/main"],
        );
        git_ok(project, &["fetch", "--quiet", "origin"]);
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
        assert!(workflow.contains("  workflow_call:\n    inputs:\n      sha:\n"));
        assert!(!workflow.contains("workflow_run"));
        assert!(!workflow.contains("Release:"));
        assert!(workflow.contains("    if: github.ref == 'refs/heads/main'\n"));
        assert!(workflow.contains("--branch main --tag"));
        assert!(workflow.contains("    environment: android-release\n"));
        assert!(workflow.contains(
            "        env:\n          RELEASE_SECRET_KEYSTORE: ${{ secrets.KEYSTORE }}\n          RELEASE_SECRET_KEYSTORE_PASSWORD: ${{ secrets.KEYSTORE_PASSWORD }}\n        run: |\n"
        ));
        // Only the sign step names secrets.
        assert_eq!(workflow.matches("${{ secrets.").count(), 2);
        assert!(workflow.contains("cargo bake --locked cargo:release:artifacts:detect"));
        assert!(workflow.contains("ref: ${{ needs.detect.outputs.sha }}"));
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
        assert!(plain.contains("    if: github.ref == 'refs/heads/trunk'\n"));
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
    fn detects_a_release_from_its_released_commit_or_its_tag() {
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
    fn rejects_a_commit_that_does_not_raise_the_version() {
        let mut environment = Environment::new();
        let fixture = released(&mut environment);
        let project = &fixture.project;

        assert!(
            error(project, "main", "", &fixture.later)
                .contains("does not raise the workspace version")
        );
        git_ok(project, &["tag", "v1.2.4", &fixture.later]);
        assert!(error(project, "main", "v1.2.4", "").contains("not a release commit"));
        // A full commit ID that the repository does not have has no version.
        assert!(error(project, "main", "", &"1".repeat(40)).contains("not a release commit"));

        project.single_package("fixture", "1.2.1");
        let lowered = commit(project, "Lower the version.");
        assert!(error(project, "main", "", &lowered).contains("lower than previous version"));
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
    }

    #[test]
    fn rejects_releases_not_published_from_the_branch() {
        let mut environment = Environment::new();
        let fixture = released(&mut environment);
        let project = &fixture.project;

        // A tag that names a release commit for another version.
        git_ok(project, &["tag", "v1.2.9", &fixture.release]);
        assert!(error(project, "main", "v1.2.9", "").contains(&format!(
            "release tag v1.2.9 names {}, which releases v1.2.3",
            fixture.release
        )));

        // A release commit and tag that never reached main.
        project.single_package("fixture", "1.2.5");
        let side = commit(project, "Bump patch version.");
        git_ok(project, &["tag", "v1.2.5", &side]);
        assert!(
            error(project, "main", "v1.2.5", "")
                .contains("not on the first-parent history of main")
        );
        assert!(
            error(project, "main", "", &side).contains("not on the first-parent history of main")
        );
        assert!(error(project, "missing", "v1.2.3", "").contains("could not read the history"));

        // A released commit whose tag names another commit.
        project.single_package("fixture", "1.2.6");
        git_ok(project, &["tag", "v1.2.6", &side]);
        let moved = commit(project, "Bump patch version.");
        assert!(error(project, "main", "", &moved).contains(&format!("names {side}")));

        // A released commit whose tag was never created.
        project.single_package("fixture", "1.2.7");
        let untagged = commit(project, "Bump patch version.");
        assert!(error(project, "main", "", &untagged).contains("v1.2.7 does not exist"));

        // A release commit that reached main only through a merge, not on its first-parent history.
        git_ok(
            project,
            &["checkout", "--quiet", "-b", "side", &fixture.later],
        );
        project.single_package("fixture", "1.2.8");
        let merged = commit(project, "Bump patch version.");
        git_ok(project, &["tag", "v1.2.8", &merged]);
        git_ok(
            project,
            &["checkout", "--quiet", "--detach", &fixture.later],
        );
        git_ok(
            project,
            &["merge", "--quiet", "--no-ff", "-m", "Merge.", "side"],
        );
        push_main(project);
        assert!(
            error(project, "main", "", &merged).contains("not on the first-parent history of main")
        );
    }

    #[test]
    fn reports_tag_prefix_and_tag_lookup_failures_for_a_released_commit() {
        let mut environment = Environment::new();
        let fixture = released(&mut environment);
        let project = &fixture.project;

        project.git_failing(
            &mut environment,
            "rev-parse --verify --quiet refs/tags/v1.2.3^{commit}",
        );
        assert!(error(project, "main", "", &fixture.release).contains("fake git failure"));

        let manifest = fs::read_to_string(project.root().join("Cargo.toml")).unwrap();
        project.write(
            "Cargo.toml",
            &format!("{manifest}\n[package.metadata.bake.release]\ntag-prefix = 42\n"),
        );
        assert!(
            error(project, "main", "", &fixture.release).contains("tag-prefix must be a string")
        );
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

        project.git_proxy(&mut environment, Some("rev-parse"));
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
        assert!(error(&not_repository, "main", "v1.2.3", "").contains("could not resolve"));

        environment.set("PATH", not_repository.root().as_os_str());
        assert!(error(&not_repository, "main", "v1.2.3", "").contains("could not run git"));
    }
}
