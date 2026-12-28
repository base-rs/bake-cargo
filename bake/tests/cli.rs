// Released under the MIT License.
// Copyright, 2026, by Samuel Williams.

use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

#[test]
fn executable_lists_standard_project_tasks() {
    let output = Command::new(env!("CARGO_BIN_EXE_bake-cargo-project"))
        .arg("--list")
        .output()
        .expect("run Bake task executable");

    assert!(output.status.success());
    let output = String::from_utf8(output.stdout).expect("task listing is UTF-8");
    assert!(output.contains("cargo:after_version_bump"));
    assert!(output.contains("test:coverage"));
    assert!(output.contains("test:external"));
    assert!(
        output
            .lines()
            .any(|line| line.split_whitespace().next() == Some("cargo:releases:github:release"))
    );
    for task in [
        "cargo:release:detect",
        "cargo:release:check",
        "cargo:release:publish",
        "cargo:release:patch",
        "cargo:release:minor",
        "cargo:release:major",
        "cargo:release:bump",
    ] {
        assert!(
            output
                .lines()
                .any(|line| line.split_whitespace().next() == Some(task))
        );
    }
    assert!(
        !output
            .lines()
            .any(|line| line.split_whitespace().next() == Some("releases:github:release"))
    );
}

#[cfg(unix)]
#[test]
fn executable_runs_release_tasks_in_a_temporary_project() {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};

    struct Project(PathBuf);

    impl Project {
        fn new() -> Self {
            let identifier = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let root = std::env::temp_dir().join(format!(
                "bake-cargo-cli-{}-{identifier}",
                std::process::id()
            ));
            fs::create_dir_all(root.join("src")).unwrap();
            fs::write(
                root.join("Cargo.toml"),
                "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[package.metadata.bake.release]\nreviewers = [\"alice\"]\n",
            )
            .unwrap();
            fs::write(root.join("src/lib.rs"), "// fixture\n").unwrap();
            fs::write(
                root.join("license.md"),
                "# MIT License\n\nCopyright, 2026, by Test User.\n",
            )
            .unwrap();
            fs::write(
                root.join("readme.md"),
                "# `fixture`\n\n## Motivation\n\nA temporary fixture.\n\n## Usage\n\nUsed to exercise Bake tasks.\n\n## Contributing\n\nOpen an Issue or Pull Request.\n\n## License\n\nMIT\n",
            )
            .unwrap();
            fs::write(
                root.join("releases.md"),
                "# Releases\n\n## Unreleased\n\nUpcoming changes.\n\n## v1.2.5\n\nUpdated release notes.\n\n## v1.2.4\n\nImprovement.\n\n## v1.2.3\n\nInitial release.\n\n## v0.1.0\n\nInitial fixture release.\n",
            )
            .unwrap();

            let status = Command::new("cargo")
                .current_dir(&root)
                .args(["generate-lockfile", "--quiet", "--offline"])
                .status()
                .unwrap();
            assert!(status.success());
            let project = Self(root);
            for arguments in [
                &["init", "--quiet", "--initial-branch=main"][..],
                &["config", "user.name", "Test User"],
                &["config", "user.email", "test@example.com"],
                &[
                    "remote",
                    "add",
                    "origin",
                    "https://github.com/socketry/fixture.git",
                ],
                &["add", "."],
                &["commit", "--quiet", "-m", "Initial fixture"],
            ] {
                project.git(arguments);
            }

            project
        }

        fn git(&self, arguments: &[&str]) -> String {
            let output = Command::new("git")
                .current_dir(&self.0)
                .args(arguments)
                .output()
                .unwrap();
            assert!(output.status.success(), "git {arguments:?} failed");
            String::from_utf8(output.stdout).unwrap().trim().to_owned()
        }

        /// Point `origin` at a local bare repository so release tasks can push.
        fn local_origin(&self) -> PathBuf {
            let origin = self.sibling("origin");
            fs::create_dir_all(&origin).unwrap();
            let status = Command::new("git")
                .current_dir(&origin)
                .args(["init", "--quiet", "--bare"])
                .status()
                .unwrap();
            assert!(status.success());
            self.git(&["remote", "set-url", "origin", origin.to_str().unwrap()]);
            origin
        }

        fn run(&self, arguments: &[&str]) -> std::process::Output {
            Command::new(env!("CARGO_BIN_EXE_bake-cargo-project"))
                .current_dir(&self.0)
                .args(arguments)
                .env("BAKE_PROJECT_ROOT", &self.0)
                .env_remove("CARGO_REGISTRY_TOKEN")
                .output()
                .unwrap()
        }

        /// A scratch directory beside the checkout, so it never dirties the Git tree.
        fn sibling(&self, suffix: &str) -> PathBuf {
            self.0.with_file_name(format!(
                "{}-{suffix}",
                self.0.file_name().unwrap().to_string_lossy()
            ))
        }

        fn run_with_fake_gh(&self, arguments: &[&str]) -> std::process::Output {
            let bin = self.sibling("bin");
            fs::create_dir_all(&bin).unwrap();
            let executable = bin.join("gh");
            fs::write(
                &executable,
                "#!/bin/sh\nif [ \"$1 $2\" = 'release view' ]; then\n  case \"$3\" in\n    v1.2.4) printf '%s' '{\"tagName\":\"v1.2.4\",\"name\":\"v1.2.4\",\"body\":\"Improvement.\",\"isDraft\":false,\"url\":\"https://github.com/socketry/fixture/releases/tag/v1.2.4\"}'; exit 0 ;;\n    v1.2.5) printf '%s' '{\"tagName\":\"v1.2.5\",\"name\":\"Old title\",\"body\":\"Old notes.\",\"isDraft\":false,\"url\":\"https://github.com/socketry/fixture/releases/tag/v1.2.5\"}'; exit 0 ;;\n  esac\n  echo 'release not found' >&2; exit 1\nfi\nif [ \"$1 $2\" = 'pr create' ]; then printf '%s\\n' \"$@\" >gh-pr-arguments.txt; echo https://github.com/socketry/fixture/pull/1; exit 0; fi\nif [ \"$1 $2\" = 'release create' ] || [ \"$1 $2\" = 'release edit' ]; then printf '%s\\n' \"$@\" >gh-arguments.txt; cat >gh-notes.md; echo \"https://github.com/socketry/fixture/releases/tag/$3\"; exit 0; fi\ncase \"$3 $4\" in\n  'GET repos/socketry/fixture/environments?per_page=100') printf '%s' '{\"environments\":[]}' ;;\n  'GET repos/socketry/fixture/rulesets?per_page=100') printf '%s' '[]' ;;\n  'GET repos/socketry/fixture') printf '%s' '{\"allow_squash_merge\":true,\"allow_merge_commit\":false,\"allow_rebase_merge\":false,\"squash_merge_commit_title\":\"PR_TITLE\",\"squash_merge_commit_message\":\"PR_BODY\",\"allow_auto_merge\":false}' ;;\n  'POST repos/socketry/fixture/rulesets') cat >/dev/null; printf '%s' '{\"id\":7}' ;;\n  'PUT repos/socketry/fixture/environments/crates-io') cat >/dev/null; printf '%s' '{\"name\":\"crates-io\"}' ;;\n  'GET repos/socketry/fixture/environments/crates-io') printf '%s' '{\"deployment_branch_policy\":{\"protected_branches\":false,\"custom_branch_policies\":true},\"protection_rules\":[]}' ;;\n  'GET repos/socketry/fixture/environments/crates-io/deployment-branch-policies?per_page=100') if [ -e gh-branch-policy ]; then printf '%s' '{\"branch_policies\":[{\"name\":\"main\",\"type\":\"branch\"}]}'; else printf '%s' '{\"branch_policies\":[]}'; fi ;;\n  'POST repos/socketry/fixture/environments/crates-io/deployment-branch-policies') cat >/dev/null; touch gh-branch-policy; printf '%s' '{\"name\":\"main\",\"type\":\"branch\"}' ;;\n  'GET repos/socketry/fixture/actions/permissions/fork-pr-contributor-approval') printf '%s' '{\"approval_policy\":\"first_time_contributors\"}' ;;\n  'PUT repos/socketry/fixture/actions/permissions/fork-pr-contributor-approval') cat >/dev/null ;;\n  'PATCH repos/socketry/fixture') cat >/dev/null; printf '%s' '{}' ;;\n  *) echo unexpected-request >&2; exit 1 ;;\nesac\n",
            )
            .unwrap();
            fs::set_permissions(&executable, fs::Permissions::from_mode(0o755)).unwrap();

            let mut paths = vec![bin];
            paths.extend(std::env::split_paths(
                &std::env::var_os("PATH").unwrap_or_default(),
            ));
            Command::new(env!("CARGO_BIN_EXE_bake-cargo-project"))
                .current_dir(&self.0)
                .args(arguments)
                .env("BAKE_PROJECT_ROOT", &self.0)
                .env("PATH", std::env::join_paths(paths).unwrap())
                .env_remove("CARGO_REGISTRY_TOKEN")
                .output()
                .unwrap()
        }
    }

    impl Drop for Project {
        fn drop(&mut self) {
            for suffix in ["origin", "bin"] {
                let _ = fs::remove_dir_all(self.sibling(suffix));
            }
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn assert_success(output: std::process::Output, task: &str) {
        assert!(
            output.status.success(),
            "{task} failed:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    let project = Project::new();
    let root: &Path = &project.0;

    assert!(
        !project
            .run(&["cargo:release:detect", "--base", "000000", "--sha", ""])
            .status
            .success()
    );
    assert!(
        !project
            .run(&["cargo:release:check", "--version", "0.1.0", "--sha", ""])
            .status
            .success()
    );
    assert!(
        !project
            .run(&["cargo:release:publish", "--version", "0.1.0", "--sha", ""])
            .status
            .success()
    );

    assert_success(project.run(&["cargo:packages"]), "cargo:packages");
    assert_success(project.run(&["cargo:release"]), "cargo:release");
    assert_success(
        project.run(&["cargo:setup:workflow"]),
        "cargo:setup:workflow",
    );
    // The generated publish workflow reports `check` in the merge queue; the project's own test workflow reports `test-result`.
    fs::write(
        root.join(".github/workflows/test.yml"),
        "on:\n  pull_request:\n  merge_group:\n    types: [checks_requested]\njobs:\n  test-result:\n    runs-on: ubuntu-latest\n",
    )
    .unwrap();
    let plan = project.run_with_fake_gh(&["cargo:setup:github:plan", "::", "output:json"]);
    let plan_output = String::from_utf8_lossy(&plan.stdout).into_owned();
    assert_success(plan, "cargo:setup:github:plan");
    assert!(
        plan_output.contains("\"type\": \"merge_queue\""),
        "{plan_output}"
    );
    // The plan shows only the merge setting the repository does not have yet.
    // The fixture reports all six, so exactly one change is listed.
    assert_eq!(
        plan_output.matches("\"current\":").count(),
        1,
        "{plan_output}"
    );
    assert!(
        plan_output.contains(
            "\"allow_auto_merge\": {\n      \"current\": false,\n      \"desired\": true\n    }"
        ),
        "{plan_output}"
    );
    // Maintainers merge their own pull requests once checks pass by default.
    assert!(
        plan_output.contains("\"required_approving_review_count\": 0"),
        "{plan_output}"
    );
    assert_success(
        project.run(&["cargo:trusted-publishing:plan", "fixture"]),
        "cargo:trusted-publishing:plan",
    );

    assert!(
        !project
            .run(&["cargo:trusted-publishing:configure", "fixture"])
            .status
            .success()
    );
    assert!(
        !project
            .run(&[
                "cargo:trusted-publishing:require",
                "fixture",
                "--required",
                "true"
            ])
            .status
            .success()
    );

    assert_success(
        project.run_with_fake_gh(&["cargo:setup:github:apply"]),
        "cargo:setup:github:apply",
    );
    let task = "cargo:releases:github:release";
    for tag in ["v1.2.3", "v1.2.4", "v1.2.5"] {
        let output = project.run_with_fake_gh(&[task, tag]);
        assert_eq!(
            String::from_utf8_lossy(&output.stdout).trim(),
            format!("https://github.com/socketry/fixture/releases/tag/{tag}")
        );
        assert_success(output, task);
    }

    fs::write(
        root.join("draft-notes.md"),
        "# Releases\n\n## v2.0.0\n\nDraft notes.\n",
    )
    .unwrap();
    assert_success(
        project.run_with_fake_gh(&[
            task,
            "v2.0.0",
            "--path",
            "draft-notes.md",
            "--draft",
            "true",
        ]),
        task,
    );
    assert!(
        fs::read_to_string(root.join("gh-arguments.txt"))
            .unwrap()
            .lines()
            .any(|argument| argument == "--draft")
    );
    assert_eq!(
        fs::read_to_string(root.join("gh-notes.md")).unwrap().trim(),
        "Draft notes."
    );

    let output = project.run(&[task, ""]);
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("tag must be a nonempty GitHub release tag")
    );
    assert!(root.join(".github/workflows/publish.yml").is_file());

    for (arguments, expected_version) in [
        (&["cargo:release:patch"][..], "0.1.1"),
        (&["cargo:release:minor"][..], "0.2.0"),
        (&["cargo:release:major"][..], "1.0.0"),
        (&["cargo:release:bump", "--version", "1.0.1"][..], "1.0.1"),
    ] {
        let project = Project::new();
        let task = arguments[0];
        assert!(
            !project
                .run(&["cargo:release:bump", "--version", "invalid"])
                .status
                .success()
        );
        assert_eq!(project.git(&["rev-parse", "--abbrev-ref", "HEAD"]), "main");
        let origin = project.local_origin();
        let output = project.run_with_fake_gh(arguments);
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        assert_success(output, task);
        let tag = format!("v{expected_version}");
        assert!(
            stdout.contains("https://github.com/socketry/fixture/pull/1"),
            "{stdout}"
        );
        assert!(
            fs::read_to_string(project.0.join("Cargo.toml"))
                .unwrap()
                .contains(&format!("version = \"{expected_version}\""))
        );
        assert!(
            fs::read_to_string(project.0.join("releases.md"))
                .unwrap()
                .contains(&format!("## {tag}\n"))
        );
        assert_eq!(
            project.git(&["rev-parse", "--abbrev-ref", "HEAD"]),
            format!("release-{tag}")
        );
        // Raising the version is what makes the commit a release, so it carries no trailer.
        assert!(
            !project
                .git(&["log", "-1", "--format=%B"])
                .contains("Release:")
        );
        assert_eq!(
            project.git(&["status", "--porcelain", "--untracked-files=no"]),
            ""
        );
        let pushed = Command::new("git")
            .current_dir(&origin)
            .args(["rev-parse", &format!("release-{tag}")])
            .output()
            .unwrap();
        assert!(pushed.status.success());
        let pr_arguments = fs::read_to_string(project.0.join("gh-pr-arguments.txt")).unwrap();
        assert!(!pr_arguments.contains("Release:"), "{pr_arguments}");
    }
}
