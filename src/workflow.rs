// Released under the MIT License.
// Copyright, 2026, by Samuel Williams.

use bake::{Context, Error, Result, Value};
use serde_json::json;
use std::fmt;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use toml_edit::{DocumentMut, Item};

use crate::cargo_support::{WorkspacePackage, run_cargo_arguments, workspace_packages};
use crate::version_support::{Version, workspace_version};

/// Detect an explicit release trailer and validate the checked-out release candidate.
#[bake::task(name = "cargo:release:detect")]
pub fn detect_release(context: &mut Context, base: String, sha: String) -> Result<Value> {
    if sha.is_empty() || sha.chars().any(char::is_control) {
        return Err(Error::new("release commit must be a nonempty Git revision"));
    }

    match validate_release(context, &base, &sha, true)? {
        Some(version) => append_release_outputs(true, &version, append_github_output),
        None => append_release_outputs(false, "", append_github_output),
    }
}

/// The version that the `Release:` trailer of `sha` requests, after checking it against the checked-out tree, or `None` without a trailer.
///
/// With `verify_notes`, the release's section of `releases.md` must also be the one generated from the target branch's history. That depends on which release tags exist, so it is checked before merging, not when an earlier release in the same run has since been tagged.
pub(crate) fn validate_release(
    context: &mut Context,
    base: &str,
    sha: &str,
    verify_notes: bool,
) -> Result<Option<String>> {
    let Some(tag) = release_trailer(context, sha)? else {
        return Ok(None);
    };
    let current = workspace_version(context)?;
    let version = current.to_string();
    let expected_tag = crate::release_tag(context, &version)?;
    if tag != expected_tag {
        return Err(Error::new(format!(
            "Release trailer must be 'Release: {expected_tag}' to match the workspace version; found {tag:?}"
        )));
    }
    if let Some(previous) = previous_versions(context, base)? {
        let previous = Version::parse(&previous)?;
        if current < previous {
            return Err(Error::new(format!(
                "workspace version {current} is lower than previous version {previous}"
            )));
        }
    }

    if !crate::release::contains_release_heading(
        &std::fs::read_to_string(context.root().join("releases.md"))
            .map_err(|error| Error::new(format!("could not read releases.md: {error}")))?,
        &tag,
    ) {
        return Err(Error::new(format!(
            "releases.md must contain a '## {tag}' heading"
        )));
    }

    let reference = format!("refs/tags/{tag}");
    let output = context
        .command("git")
        .args(["rev-list", "-n", "1", reference.as_str()])
        .output()?;
    if output.status.success() && String::from_utf8_lossy(&output.stdout).trim() != sha {
        return Err(Error::new(format!(
            "tag {tag} already exists at a different commit"
        )));
    }

    // The committed notes must be those generated from the history of the
    // checked-out candidate's first parent, the target branch, which catches
    // hand edits and changes merged after the release was prepared.
    if verify_notes {
        bake_releases::verify(
            context,
            tag,
            "HEAD".to_owned(),
            PathBuf::from("releases.md"),
            None,
            Vec::new(),
            Vec::new(),
            None,
        )?;
    }

    Ok(Some(version))
}

pub(crate) fn release_trailer(context: &Context, sha: &str) -> Result<Option<String>> {
    // Inspect exactly this commit, never an ancestor or a matching line in prose.
    // `format:` avoids adding a newline: no trailer and an empty trailer stay distinct.
    let output = context
        .command("git")
        .args([
            "show",
            "--no-patch",
            "--format=format:%(trailers:key=Release,valueonly,unfold)",
            "--end-of-options",
            &format!("{sha}^{{commit}}"),
            "--",
        ])
        .output()?;
    if !output.status.success() {
        return Err(Error::new(format!(
            "could not read release commit {sha}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let mut trailers = text.lines();
    let trailer = trailers.next();
    if trailers.next().is_some() {
        return Err(Error::new(
            "release commit must contain exactly one Release trailer",
        ));
    }
    Ok(trailer.map(str::to_owned))
}

fn append_release_outputs(
    changed: bool,
    version: &str,
    mut append: impl FnMut(&str, &str) -> Result<()>,
) -> Result<Value> {
    append("release", if changed { "true" } else { "false" })?;
    append("version", version)?;

    Ok(json!({"release": changed, "version": version}))
}

/// Check whether any publishable workspace package still needs uploading.
#[bake::task(name = "cargo:publish:pending")]
pub fn pending_packages(context: &mut Context, version: String) -> Result<Value> {
    let (pending, _) = publication_state(context, &version)?;
    let names: Vec<_> = pending
        .iter()
        .map(|package| package.name.as_str())
        .collect();
    let has_packages = !pending.is_empty();
    append_github_output("has_packages", if has_packages { "true" } else { "false" })?;

    Ok(json!({"has_packages": has_packages, "packages": names}))
}

/// Publish remaining workspace packages, create the release tag, and sync the GitHub Release.
///
/// With `--dry`, report what it would do without publishing, tagging, or
/// changing the GitHub Release: the same report, marked `dry`, with the
/// packages it would publish and no release URL.
#[bake::task(name = "cargo:release:publish", text)]
pub fn publish_release(
    context: &mut Context,
    version: String,
    sha: String,
    #[bake(default = false)] dry: bool,
) -> Result<Publication> {
    if sha.is_empty() || sha.chars().any(char::is_control) {
        return Err(Error::new("release commit must be a nonempty Git revision"));
    }

    let tag = crate::release_tag(context, &version)?;
    let (pending, published) = publication_state(context, &version)?;
    let names = |packages: &[WorkspacePackage]| -> Vec<String> {
        packages
            .iter()
            .map(|package| package.name.clone())
            .collect()
    };
    if dry {
        return Ok(Publication {
            dry: true,
            tag,
            published: names(&pending),
            already_published: names(&published),
            github_release: None,
        });
    }
    let mut published_packages = Vec::new();
    if !pending.is_empty() {
        let mut arguments = vec![
            "publish".to_owned(),
            "--workspace".to_owned(),
            "--locked".to_owned(),
        ];
        for package in &published {
            arguments.extend(["--exclude".to_owned(), package.name.clone()]);
        }
        run_cargo_arguments(context, &arguments)?;
        published_packages = names(&pending);
        tracing::info!(packages = ?published_packages, version, "Published to crates.io");
    }

    create_release_tag(context, &tag, &sha)?;
    tracing::info!(tag, sha, "Pushed the release tag");
    let url = crate::releases::github::release(
        context,
        tag.clone(),
        PathBuf::from("releases.md"),
        false,
    )?;

    Ok(Publication {
        dry: false,
        tag,
        published: published_packages,
        already_published: names(&published),
        github_release: Some(url),
    })
}

/// What `cargo:release:publish` did, or with `--dry` would do.
#[derive(Debug, serde::Serialize)]
pub struct Publication {
    /// Whether this is a preview, which changed nothing and has no GitHub
    /// Release.
    pub dry: bool,
    /// The release tag.
    pub tag: String,
    /// The packages published to crates.io, or that would be.
    pub published: Vec<String>,
    /// The packages whose version was already on crates.io.
    pub already_published: Vec<String>,
    /// The GitHub Release's URL, or `None` for a preview.
    pub github_release: Option<String>,
}

impl fmt::Display for Publication {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let list = |packages: &[String]| {
            if packages.is_empty() {
                "none".to_owned()
            } else {
                packages.join(", ")
            }
        };
        // A preview has no GitHub Release, and a real run always has one.
        let (release, action) = match &self.github_release {
            None => (
                format!("Would release {}; nothing was changed.", self.tag),
                "Would publish",
            ),
            Some(url) => (format!("Released {}: {url}", self.tag), "Published"),
        };
        write!(
            formatter,
            "{release}\n{action} to crates.io: {}\nAlready published: {}",
            list(&self.published),
            list(&self.already_published)
        )
    }
}

fn publication_state(
    context: &Context,
    version: &str,
) -> Result<(Vec<WorkspacePackage>, Vec<WorkspacePackage>)> {
    let expected = Version::parse(version)?;
    let packages = workspace_packages(context)?;
    if packages.is_empty() {
        return Err(Error::new("the workspace has no publishable packages"));
    }

    for package in &packages {
        let package_version = Version::parse(&package.version)?;
        if package_version != expected {
            return Err(Error::new(format!(
                "{} has version {}, expected {version}",
                package.name, package.version
            )));
        }
    }

    let mut pending = Vec::new();
    let mut published = Vec::new();
    for package in packages {
        if crate::crates_io::version_is_published(&package.name, version)? {
            published.push(package);
        } else {
            pending.push(package);
        }
    }

    Ok((pending, published))
}

pub(crate) fn previous_versions(context: &Context, base: &str) -> Result<Option<String>> {
    if base.is_empty() || base.bytes().all(|byte| byte == b'0') {
        return Ok(None);
    }

    let root = context
        .root()
        .canonicalize()
        .map_err(|error| Error::new(format!("could not resolve project root: {error}")))?;
    let Some(root_source) = revision_file(context, base, Path::new("Cargo.toml"))? else {
        return Ok(None);
    };
    let root_document = parse_manifest(&root_source, "previous workspace Cargo.toml")?;
    let previous_workspace_version = root_document
        .get("workspace")
        .and_then(Item::as_table)
        .and_then(|workspace| workspace.get("package"))
        .and_then(Item::as_table)
        .and_then(|package| package.get("version"))
        .and_then(Item::as_str)
        .map(str::to_owned);

    let mut versions = Vec::new();
    for package in workspace_packages(context)? {
        let manifest = Path::new(&package.manifest_path);
        let relative = manifest.strip_prefix(&root).map_err(|_| {
            Error::new(format!(
                "workspace package manifest {} is outside the project root",
                manifest.display()
            ))
        })?;
        let Some(source) = revision_file(context, base, relative)? else {
            continue;
        };
        let document = parse_manifest(&source, &relative.display().to_string())?;
        let previous_name = document
            .get("package")
            .and_then(|package| package.get("name"))
            .and_then(Item::as_str);
        if previous_name != Some(package.name.as_str()) {
            continue;
        }
        if let Some(version) = package_version(&document, previous_workspace_version.as_deref()) {
            versions.push(version);
        }
    }

    let unique: std::collections::BTreeSet<_> = versions.into_iter().collect();
    if unique.len() > 1 {
        return Err(Error::new(format!(
            "previous publishable packages did not share one version: {}",
            unique.into_iter().collect::<Vec<_>>().join(", ")
        )));
    }

    Ok(unique.into_iter().next())
}

fn revision_file(context: &Context, revision: &str, path: &Path) -> Result<Option<String>> {
    let object = format!("{revision}:{}", path.display());
    let output = context.command("git").args(["show", &object]).output()?;
    if !output.status.success() {
        return Ok(None);
    }

    match String::from_utf8(output.stdout) {
        Ok(source) => Ok(Some(source)),
        Err(error) => Err(Error::new(format!("{object} is not UTF-8: {error}"))),
    }
}

fn parse_manifest(source: &str, description: &str) -> Result<DocumentMut> {
    match source.parse::<DocumentMut>() {
        Ok(document) => Ok(document),
        Err(error) => Err(Error::new(format!(
            "could not parse {description}: {error}"
        ))),
    }
}

fn package_version(document: &DocumentMut, workspace_version: Option<&str>) -> Option<String> {
    let version = document
        .get("package")
        .and_then(Item::as_table_like)?
        .get("version")?;
    if let Some(version) = version.as_str() {
        return Some(version.to_owned());
    }

    let inherits_workspace_version = match version.as_table_like() {
        Some(table) => table.get("workspace").and_then(Item::as_bool) == Some(true),
        None => false,
    };
    if inherits_workspace_version {
        return workspace_version.map(str::to_owned);
    }

    None
}

fn create_release_tag(context: &Context, tag: &str, sha: &str) -> Result<()> {
    let reference = format!("refs/tags/{tag}");
    let output = context
        .command("git")
        .args(["rev-list", "-n", "1", reference.as_str()])
        .output()?;
    if output.status.success() {
        if String::from_utf8_lossy(&output.stdout).trim() != sha {
            return Err(Error::new(format!(
                "tag {tag} already exists at a different commit"
            )));
        }
    } else {
        run_git(
            context,
            &[
                "config".to_owned(),
                "user.name".to_owned(),
                "github-actions[bot]".to_owned(),
            ],
        )?;
        run_git(
            context,
            &[
                "config".to_owned(),
                "user.email".to_owned(),
                "41898282+github-actions[bot]@users.noreply.github.com".to_owned(),
            ],
        )?;
        run_git(
            context,
            &[
                "tag".to_owned(),
                "-a".to_owned(),
                tag.to_owned(),
                sha.to_owned(),
                "-m".to_owned(),
                format!("Release {tag}"),
            ],
        )?;
    }

    let arguments = push_arguments(&reference, |name| std::env::var_os(name));
    // Name the push without the credential configuration, which only adds noise.
    run_git_as(context, &arguments, &format!("push origin {reference}"))
        .map_err(|error| explain_tag_push_failure(error, tag, sha))
}

/// Explain the one tag push failure the workflow cannot fix itself (#59):
/// GitHub refuses a tag whose commit has workflow files that differ from the
/// default branch's, because the Actions token never has the `workflows`
/// permission. By then the packages are published, so the release is
/// finished by pushing the tag with another credential and re-running.
fn explain_tag_push_failure(error: Error, tag: &str, sha: &str) -> Error {
    if !error.to_string().contains("workflows` permission")
        && !error.to_string().contains("workflows permission")
    {
        return error;
    }
    Error::new(format!(
        "GitHub refused the release tag because {sha}'s workflow files differ from the default branch's, which the workflow's token may not push; the packages are published. Push the tag yourself with `git tag -a {tag} {sha} -m \"Release {tag}\" && git push origin {tag}`, then re-run this job, which keeps a tag that already names this commit and updates the GitHub Release: {error}"
    ))
}

/// Push one reference. In GitHub Actions, generated workflows check out without persisting credentials, so a nonempty `GH_TOKEN` authenticates this push through a credential helper scoped to the workflow's GitHub server, which reads the token from the environment and keeps it out of command arguments. Elsewhere, the user's own git credentials apply.
fn push_arguments(
    reference: &str,
    variable: impl Fn(&str) -> Option<std::ffi::OsString>,
) -> Vec<String> {
    let mut arguments = Vec::new();
    let in_actions = variable("GITHUB_ACTIONS").is_some_and(|value| value == "true");
    let has_token = variable("GH_TOKEN").is_some_and(|token| !token.is_empty());
    if in_actions && has_token {
        let server = variable("GITHUB_SERVER_URL")
            .map(|server| server.to_string_lossy().trim_end_matches('/').to_owned())
            .filter(|server| !server.is_empty())
            .unwrap_or_else(|| "https://github.com".to_owned());
        arguments.extend([
            "-c".to_owned(),
            format!("credential.{server}.helper="),
            "-c".to_owned(),
            format!("credential.{server}.helper=!f() {{ test \"$1\" = get && echo username=x-access-token && echo \"password=$GH_TOKEN\"; }}; f"),
        ]);
    }
    arguments.extend(["push".to_owned(), "origin".to_owned(), reference.to_owned()]);
    arguments
}

pub(crate) fn run_git(context: &Context, arguments: &[String]) -> Result<()> {
    run_git_as(context, arguments, &arguments.join(" "))
}

/// Run git, describing it in errors as `git {description}`.
fn run_git_as(context: &Context, arguments: &[String], description: &str) -> Result<()> {
    let output = context.command("git").args(arguments).output()?;
    if output.status.success() {
        Ok(())
    } else {
        Err(Error::new(format!(
            "git {description} failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )))
    }
}

pub(crate) fn append_github_output(name: &str, value: &str) -> Result<()> {
    let Some(path) = std::env::var_os("GITHUB_OUTPUT") else {
        return Ok(());
    };

    let mut output = OpenOptions::new().append(true).create(true).open(path)?;
    write_github_output(&mut output, name, value)
}

fn write_github_output(output: &mut impl Write, name: &str, value: &str) -> Result<()> {
    writeln!(output, "{name}={value}")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{Environment, Project, shell_quote};
    use bake::{Context, Registry};
    use std::fs;
    use std::process::{Command, Output};

    fn release_project(version: &str) -> Project {
        let project = Project::new();
        project.single_package("fixture", version);
        project.write(
            "releases.md",
            &format!("# Releases\n\n## v{version}\n\nRelease notes.\n"),
        );
        project
    }

    /// A project whose release notes have no section for its version yet.
    fn unreleased_project(version: &str) -> Project {
        let project = Project::new();
        project.single_package("fixture", version);
        project.write("releases.md", "# Releases\n");
        project
    }

    /// Write the release's section of `releases.md` from Git history, as the
    /// release hook does before the release commit.
    fn prepare_notes(project: &Project, tag: &str) {
        bake_releases::update(
            &mut context(project),
            tag.to_owned(),
            PathBuf::from("releases.md"),
            None,
            Vec::new(),
            Vec::new(),
            None,
        )
        .unwrap();
    }

    fn git(project: &Project, arguments: &[&str]) -> Output {
        Command::new("git")
            .current_dir(project.root())
            .args(arguments)
            .output()
            .unwrap()
    }

    fn git_ok(project: &Project, arguments: &[&str]) -> String {
        let output = git(project, arguments);
        assert!(output.status.success());
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    }

    fn initialize_git(project: &Project, remote: bool) -> String {
        git_ok(project, &["init", "--quiet"]);
        git_ok(project, &["config", "user.name", "Test User"]);
        git_ok(project, &["config", "user.email", "test@example.com"]);
        git_ok(project, &["add", "-A"]);
        git_ok(project, &["commit", "--quiet", "-m", "fixture"]);

        if remote {
            let origin = project.root().join("origin.git");
            let output = Command::new("git")
                .current_dir(project.root())
                .args(["init", "--bare", "--quiet"])
                .arg(&origin)
                .output()
                .unwrap();
            assert!(output.status.success());
            let output = Command::new("git")
                .current_dir(project.root())
                .args(["remote", "add", "origin"])
                .arg(origin)
                .output()
                .unwrap();
            assert!(output.status.success());
        }

        git_ok(project, &["rev-parse", "HEAD"])
    }

    fn commit(project: &Project) -> String {
        commit_message(project, "Bump patch version.\n\nRelease: v1.2.3")
    }

    fn commit_message(project: &Project, message: &str) -> String {
        git_ok(project, &["add", "-A"]);
        git_ok(
            project,
            &["commit", "--quiet", "--allow-empty", "-m", message],
        );
        git_ok(project, &["rev-parse", "HEAD"])
    }

    fn install_gh(project: &Project, environment: &mut Environment) {
        let notes = shell_quote(&project.root().join("gh-release-notes"));
        project.executable(
            "gh",
            &format!(
                "#!/bin/sh\nif [ \"$1 $2\" = 'release view' ]; then echo 'release not found' >&2; exit 1; fi\nif [ \"$1 $2\" = 'release create' ]; then cat > {notes}; echo 'https://github.com/socketry/fixture/releases/tag/v1.2.3'; exit 0; fi\necho unexpected-gh-command >&2; exit 1\n"
            ),
        );
        environment.prepend_path(&project.root().join("bin"));
    }

    fn set_release_output(environment: &mut Environment, project: &Project) -> PathBuf {
        let path = project.root().join("github-output");
        environment.set("GITHUB_OUTPUT", path.as_os_str());
        path
    }

    fn prepare_workspace(project: &Project, environment: &mut Environment) {
        project.cargo_proxy(environment, None);
    }

    fn context(project: &Project) -> Context {
        project.context()
    }

    fn workflow_registry() -> Registry {
        let mut registry = Registry::new();
        for registration in bake::__private::TASK_REGISTRATIONS {
            let task = (registration.factory)();
            if [
                "cargo:release:detect",
                "cargo:publish:pending",
                "cargo:release:publish",
            ]
            .contains(&task.name())
            {
                registry.register(task).unwrap();
            }
        }
        registry
    }

    #[test]
    fn registered_publish_tasks_dispatch_to_their_handlers() {
        let project = Project::new();

        let error = workflow_registry()
            .run_arguments(
                project.root(),
                &[
                    "cargo:release:detect".to_owned(),
                    "--base".to_owned(),
                    "000000".to_owned(),
                    "--sha".to_owned(),
                    String::new(),
                ],
            )
            .unwrap_err();
        assert!(error.to_string().contains("release commit"));

        let error = workflow_registry()
            .run_arguments(
                project.root(),
                &[
                    "cargo:publish:pending".to_owned(),
                    "--version".to_owned(),
                    "invalid".to_owned(),
                ],
            )
            .unwrap_err();
        assert!(error.to_string().contains("stable MAJOR.MINOR.PATCH"));

        let error = workflow_registry()
            .run_arguments(
                project.root(),
                &[
                    "cargo:release:publish".to_owned(),
                    "--version".to_owned(),
                    "0.1.0".to_owned(),
                    "--sha".to_owned(),
                    String::new(),
                ],
            )
            .unwrap_err();
        assert!(error.to_string().contains("release commit"));
    }

    fn set_crates_io_api(environment: &mut Environment, api: &str) {
        environment.set("BAKE_TEST_CRATES_IO_API", api);
    }

    #[test]
    fn propagates_release_output_failures() {
        for fail_on in ["release", "version"] {
            assert!(
                append_release_outputs(true, "1.2.3", |name, _| {
                    if name == fail_on {
                        Err(Error::new(format!("failed to append {name}")))
                    } else {
                        Ok(())
                    }
                })
                .unwrap_err()
                .to_string()
                .contains(fail_on)
            );
        }

        struct RejectWrite;

        impl Write for RejectWrite {
            fn write(&mut self, _buffer: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other("output is unavailable"))
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        assert!(
            write_github_output(&mut RejectWrite, "release", "true")
                .unwrap_err()
                .to_string()
                .contains("output is unavailable")
        );
        let mut writer = RejectWrite;
        assert!(writer.flush().is_ok());

        let mut environment = Environment::new();
        let project = release_project("1.2.3");
        prepare_workspace(&project, &mut environment);
        let output_directory = project.root().join("github-output-directory");
        fs::create_dir(&output_directory).unwrap();
        environment.set("GITHUB_OUTPUT", output_directory.as_os_str());
        let (api, server) = crate::crates_io::tests::mock_server(vec![(404, "crate not found")]);
        set_crates_io_api(&mut environment, &api);

        assert!(pending_packages(&mut context(&project), "1.2.3".to_owned()).is_err());
        server.join().unwrap();
    }

    #[test]
    fn detects_a_new_release_and_appends_github_outputs() {
        let mut environment = Environment::new();
        let project = release_project("1.2.2");
        prepare_workspace(&project, &mut environment);
        let base = initialize_git(&project, false);

        project.write(
            "Cargo.toml",
            "[package]\nname = \"fixture\"\nversion = \"1.2.3\"\nedition = \"2024\"\n",
        );
        prepare_notes(&project, "v1.2.3");
        let sha = commit(&project);
        let output = set_release_output(&mut environment, &project);

        let result = detect_release(&mut context(&project), base, sha).unwrap();

        assert_eq!(result, json!({"release": true, "version": "1.2.3"}));
        assert_eq!(
            fs::read_to_string(output).unwrap(),
            "release=true\nversion=1.2.3\n"
        );
    }

    #[test]
    fn detects_an_initial_release_when_the_base_has_no_cargo_manifest() {
        let mut environment = Environment::new();
        let project = Project::new();
        project.write("README.md", "Initial project overview.\n");
        project.write("releases.md", "# Releases\n");
        prepare_workspace(&project, &mut environment);
        let base = initialize_git(&project, false);

        project.single_package("fixture", "1.2.3");
        prepare_notes(&project, "v1.2.3");
        let sha = commit(&project);
        let output = set_release_output(&mut environment, &project);

        let result = detect_release(&mut context(&project), base, sha).unwrap();

        assert_eq!(result, json!({"release": true, "version": "1.2.3"}));
        assert_eq!(
            fs::read_to_string(output).unwrap(),
            "release=true\nversion=1.2.3\n"
        );
    }

    #[test]
    fn reports_detect_release_metadata_previous_version_and_git_errors() {
        let mut environment = Environment::new();
        let metadata_failure = release_project("1.2.3");
        initialize_git(&metadata_failure, false);
        let sha = commit(&metadata_failure);
        environment.set(
            "CARGO",
            metadata_failure.root().join("missing-cargo").as_os_str(),
        );
        assert!(detect_release(&mut context(&metadata_failure), String::new(), sha,).is_err());

        let invalid_previous = release_project("not-a-version");
        let base = initialize_git(&invalid_previous, false);
        invalid_previous.write(
            "Cargo.toml",
            "[package]\nname = \"fixture\"\nversion = \"1.2.3\"\nedition = \"2024\"\n",
        );
        invalid_previous.write("releases.md", "# Releases\n\n## v1.2.3\n\nNotes.\n");
        invalid_previous.cargo_proxy(&mut environment, None);
        let sha = commit(&invalid_previous);
        assert!(
            detect_release(&mut context(&invalid_previous), base, sha)
                .unwrap_err()
                .to_string()
                .contains("stable MAJOR.MINOR.PATCH")
        );

        let missing_git = release_project("1.2.3");
        missing_git.cargo_proxy(&mut environment, None);
        environment.set("PATH", missing_git.root().as_os_str());
        assert!(
            detect_release(
                &mut context(&missing_git),
                "base-revision".to_owned(),
                "deadbeef".to_owned(),
            )
            .is_err()
        );
        assert!(
            detect_release(
                &mut context(&missing_git),
                "000000".to_owned(),
                "deadbeef".to_owned(),
            )
            .is_err()
        );
    }

    #[test]
    fn skips_an_unchanged_release_and_allows_missing_github_output() {
        let mut environment = Environment::new();
        environment.remove("GITHUB_OUTPUT");
        let project = release_project("1.2.3");
        prepare_workspace(&project, &mut environment);
        let base = initialize_git(&project, false);

        let result = detect_release(&mut context(&project), base.clone(), base).unwrap();

        assert_eq!(result, json!({"release": false, "version": ""}));
    }

    #[test]
    fn rejects_invalid_revisions_lower_versions_missing_notes_and_conflicting_tags() {
        let mut environment = Environment::new();
        let project = release_project("1.2.3");
        prepare_workspace(&project, &mut environment);
        let base = initialize_git(&project, false);
        let mut context = context(&project);

        assert!(detect_release(&mut context, base.clone(), String::new()).is_err());
        assert!(detect_release(&mut context, base.clone(), "bad\nsha".to_owned()).is_err());

        project.write(
            "Cargo.toml",
            "[package]\nname = \"fixture\"\nversion = \"1.2.2\"\nedition = \"2024\"\n",
        );
        let sha = commit_message(&project, "Bump patch version.\n\nRelease: v1.2.2");
        assert!(
            detect_release(&mut context, base.clone(), sha)
                .unwrap_err()
                .to_string()
                .contains("lower than previous version")
        );

        project.write(
            "Cargo.toml",
            "[package]\nname = \"fixture\"\nversion = \"1.2.4\"\nedition = \"2024\"\n",
        );
        fs::remove_file(project.root().join("releases.md")).unwrap();
        let sha = commit_message(&project, "Bump patch version.\n\nRelease: v1.2.4");
        assert!(
            detect_release(&mut context, String::new(), sha.clone())
                .unwrap_err()
                .to_string()
                .contains("could not read releases.md")
        );
        project.write("releases.md", "# Releases\n\n## v1.2.3\n\nOld notes.\n");
        assert!(
            detect_release(&mut context, String::new(), sha.clone())
                .unwrap_err()
                .to_string()
                .contains("must contain a '## v1.2.4' heading")
        );

        project.write("releases.md", "# Releases\n\n## v1.2.4\n\nNew notes.\n");
        git_ok(&project, &["tag", "v1.2.4", &base]);
        assert!(
            detect_release(&mut context, String::new(), sha.clone())
                .unwrap_err()
                .to_string()
                .contains("already exists at a different commit")
        );
    }

    #[test]
    fn reports_manifest_and_tag_lookup_failures_after_reading_the_trailer() {
        let mut environment = Environment::new();
        let project = release_project("1.2.3");
        prepare_workspace(&project, &mut environment);
        project.write("Cargo.toml", "not valid toml");
        let base = initialize_git(&project, false);
        project.single_package("fixture", "1.2.3");
        let sha = commit(&project);
        assert!(
            detect_release(&mut context(&project), base, sha.clone())
                .unwrap_err()
                .to_string()
                .contains("could not parse previous workspace")
        );

        let fake_git = project.executable("git", "#!/bin/sh\nprintf 'v1.2.3\\n'\n/bin/rm \"$0\"\n");
        environment.set("PATH", fake_git.parent().unwrap().as_os_str());
        assert!(detect_release(&mut context(&project), String::new(), sha).is_err());
    }

    #[test]
    fn requires_one_exact_release_tag_trailer() {
        let mut environment = Environment::new();
        let project = release_project("1.2.3");
        prepare_workspace(&project, &mut environment);
        let base = initialize_git(&project, false);
        for trailers in [
            "Release:",
            "Release: 1.2.3",
            "Release: v1.2.4",
            "Release: v01.2.3",
            "Release: v1.2.3. Build it.",
            "Release: v1.2.3\n extra text",
            "Release: v1.2.3\nRelease: v1.2.3",
            "Release: v1.2.3\nRelease: v1.2.4",
        ] {
            let sha = commit_message(&project, &format!("Bump patch version.\n\n{trailers}"));
            let error = detect_release(&mut context(&project), base.clone(), sha).unwrap_err();
            assert!(error.to_string().contains("Release"), "{trailers}: {error}");
        }
        for sha in ["missing-revision", "--all", "HEAD:Cargo.toml"] {
            assert!(
                detect_release(&mut context(&project), base.clone(), sha.to_owned())
                    .unwrap_err()
                    .to_string()
                    .contains("could not read release commit")
            );
        }
    }

    #[test]
    fn releases_prepared_versions_and_accepts_other_git_trailers() {
        let mut environment = Environment::new();
        let project = unreleased_project("1.2.3");
        prepare_workspace(&project, &mut environment);
        let base = initialize_git(&project, false);
        prepare_notes(&project, "v1.2.3");
        let sha = commit_message(
            &project,
            "Bump patch version.\n\nReviewed-by: Test User <test@example.com>\nRelease: v1.2.3\nSigned-off-by: Test User <test@example.com>",
        );
        git_ok(&project, &["tag", "v1.2.3", &sha]);
        assert_eq!(
            detect_release(&mut context(&project), base, sha).unwrap(),
            json!({"release": true, "version": "1.2.3"})
        );
    }

    #[test]
    fn ignores_prose_version_changes_and_release_trailers_on_ancestors() {
        let mut environment = Environment::new();
        let project = release_project("1.2.2");
        prepare_workspace(&project, &mut environment);
        let base = initialize_git(&project, false);
        project.single_package("fixture", "1.2.3");
        commit(&project);
        for message in [
            "Bump patch version.",
            "Release: v1.2.3",
            "Document releases.\n\nRelease: v1.2.3\n\nThis is an example, not a trailer.",
            "Document releases.\n\nExample: Release: v1.2.3",
        ] {
            let sha = commit_message(&project, message);
            assert_eq!(
                detect_release(&mut context(&project), base.clone(), sha).unwrap(),
                json!({"release": false, "version": ""})
            );
        }
    }

    #[test]
    fn detects_an_initial_release_after_renaming_a_package_and_resetting_its_version() {
        let mut environment = Environment::new();
        let project = release_project("1.2.3");
        prepare_workspace(&project, &mut environment);
        let base = initialize_git(&project, false);
        project.single_package("renamed-fixture", "0.1.0");
        prepare_notes(&project, "v0.1.0");
        let sha = commit_message(&project, "Bump minor version.\n\nRelease: v0.1.0");
        assert_eq!(
            detect_release(&mut context(&project), base, sha).unwrap(),
            json!({"release": true, "version": "0.1.0"})
        );
    }

    #[test]
    fn invalid_prefix_prevents_release_preparation_detection_and_publication() {
        let mut environment = Environment::new();
        let project = release_project("1.2.3");
        prepare_workspace(&project, &mut environment);
        let manifest = fs::read_to_string(project.root().join("Cargo.toml")).unwrap();
        project.write(
            "Cargo.toml",
            &format!("{manifest}\n[workspace.metadata.bake.release]\ntag-prefix = 42\n"),
        );
        initialize_git(&project, false);
        let sha = commit(&project);
        let expected = "tag-prefix must be a string";
        assert!(
            crate::release::prepare(&context(&project), "1.2.3")
                .unwrap_err()
                .to_string()
                .contains(expected)
        );
        assert!(
            detect_release(&mut context(&project), "".to_owned(), sha.clone())
                .unwrap_err()
                .to_string()
                .contains(expected)
        );
        assert!(
            publish_release(&mut context(&project), "1.2.3".to_owned(), sha, false)
                .unwrap_err()
                .to_string()
                .contains(expected)
        );
        assert!(!project.cargo_arguments().contains("package --locked"));
        assert!(!project.cargo_arguments().contains("publish --locked"));

        project.single_package("fixture", "1.2.3");
        let cargo = project.executable(
            "cargo-unavailable",
            "#!/bin/sh\necho metadata denied >&2; exit 1\n",
        );
        environment.set("CARGO", cargo.as_os_str());
        assert!(
            publish_release(
                &mut context(&project),
                "1.2.3".to_owned(),
                "HEAD".to_owned(),
                false
            )
            .unwrap_err()
            .to_string()
            .contains("metadata denied")
        );
    }

    #[test]
    fn releases_a_renamed_package_without_replacing_historical_tags_or_notes() {
        let mut environment = Environment::new();
        let project = release_project("1.2.3");
        // Notes written before the switch to generated notes are kept.
        project.write(
            "releases.md",
            "# Releases\n\n## Unreleased\n\nRenamed package.\n\n## v0.1.0\n\nHistorical package.\n",
        );
        prepare_workspace(&project, &mut environment);
        let base = initialize_git(&project, true);
        git_ok(&project, &["tag", "v0.1.0"]);

        project.single_package("renamed-fixture", "0.1.0");
        let manifest = fs::read_to_string(project.root().join("Cargo.toml")).unwrap();
        project.write(
            "Cargo.toml",
            &format!("{manifest}\n[workspace.metadata.bake.release]\ntag-prefix = 'base-v'\n"),
        );
        prepare_notes(&project, "base-v0.1.0");
        let sha = commit_message(&project, "Rename the package.\n\nRelease: base-v0.1.0");

        assert_eq!(
            crate::release::prepare(&context(&project), "0.1.0").unwrap()["tag"],
            "base-v0.1.0"
        );
        assert_eq!(
            detect_release(&mut context(&project), base.clone(), sha.clone()).unwrap(),
            json!({"release": true, "version": "0.1.0"})
        );

        install_gh(&project, &mut environment);
        let (api, server) = crate::crates_io::tests::mock_server(vec![(404, "crate not found")]);
        set_crates_io_api(&mut environment, &api);
        let result = publish_release(
            &mut context(&project),
            "0.1.0".to_owned(),
            sha.clone(),
            false,
        )
        .unwrap();
        let result = serde_json::to_value(&result).unwrap();

        assert_eq!(result["tag"], "base-v0.1.0");
        assert_eq!(
            git_ok(&project, &["rev-parse", "refs/tags/base-v0.1.0^{}"]),
            sha
        );
        assert_eq!(git_ok(&project, &["rev-parse", "refs/tags/v0.1.0"]), base);
        let notes = fs::read_to_string(project.root().join("gh-release-notes")).unwrap();
        assert!(notes.contains("Renamed package."));
        assert!(!notes.contains("Historical package."));
        server.join().unwrap();
    }

    #[test]
    fn validates_the_merge_candidate_using_the_pull_request_head_trailer() {
        let mut environment = Environment::new();
        let project = unreleased_project("1.2.3");
        prepare_workspace(&project, &mut environment);
        let base = initialize_git(&project, false);
        git_ok(&project, &["checkout", "-b", "release"]);
        prepare_notes(&project, "v1.2.3");
        let head = commit(&project);
        let merge = |change: Option<(&str, &str)>| {
            git_ok(&project, &["checkout", "--quiet", "--detach", &base]);
            if let Some((path, subject)) = change {
                project.write(path, "A concurrent main branch change.\n");
                git_ok(&project, &["add", path]);
                git_ok(&project, &["commit", "--quiet", "-m", subject]);
            }
            git_ok(
                &project,
                &["merge", "--no-ff", "release", "-m", "Merge release branch."],
            );
            git_ok(&project, &["rev-parse", "HEAD"])
        };

        let candidate = merge(None);
        assert_eq!(
            detect_release(&mut context(&project), base.clone(), candidate).unwrap(),
            json!({"release": false, "version": ""})
        );
        assert_eq!(
            detect_release(&mut context(&project), base.clone(), head.clone()).unwrap(),
            json!({"release": true, "version": "1.2.3"})
        );

        // Maintenance-only changes appear in no notes, so they do not make the release stale.
        merge(Some((".github/workflows/test.yml", "Update CI.")));
        assert_eq!(
            detect_release(&mut context(&project), base.clone(), head.clone()).unwrap(),
            json!({"release": true, "version": "1.2.3"})
        );

        // A change merged after the release was prepared is missing from its notes.
        merge(Some(("unrelated.txt", "Update main.")));
        let error = detect_release(&mut context(&project), base.clone(), head.clone()).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("differs from the notes generated"),
            "{error}"
        );

        project.single_package("fixture", "1.2.4");
        assert!(
            detect_release(&mut context(&project), base, head)
                .unwrap_err()
                .to_string()
                .contains("match the workspace version")
        );
    }

    #[test]
    fn rejects_release_notes_edited_by_hand() {
        let mut environment = Environment::new();
        let project = unreleased_project("1.2.3");
        prepare_workspace(&project, &mut environment);
        let base = initialize_git(&project, false);
        prepare_notes(&project, "v1.2.3");
        let notes = fs::read_to_string(project.root().join("releases.md")).unwrap();
        project.write(
            "releases.md",
            &notes.replace("- fixture", "- A hand-written line."),
        );
        let sha = commit(&project);

        let error = detect_release(&mut context(&project), base, sha).unwrap_err();
        assert!(
            error.to_string().contains("A hand-written line."),
            "{error}"
        );
    }

    #[test]
    fn reads_previous_workspace_versions_and_handles_missing_package_manifests() {
        let mut environment = Environment::new();
        let project = Project::new();
        project.write(
            "Cargo.toml",
            "[workspace]\nmembers = []\nresolver = \"3\"\n\n[workspace.package]\nversion = \"1.2.2\"\nedition = \"2024\"\n",
        );
        prepare_workspace(&project, &mut environment);
        let base = initialize_git(&project, false);
        project.write(
            "Cargo.toml",
            "[workspace]\nmembers = [\"crates/fixture\"]\nresolver = \"3\"\n\n[workspace.package]\nversion = \"1.2.3\"\nedition = \"2024\"\n",
        );
        project.write(
            "crates/fixture/Cargo.toml",
            "[package]\nname = \"fixture\"\nversion.workspace = true\nedition.workspace = true\n",
        );
        project.write("crates/fixture/src/lib.rs", "// fixture\n");

        assert_eq!(previous_versions(&context(&project), &base).unwrap(), None);
        assert_eq!(
            previous_versions(&context(&project), "000000").unwrap(),
            None
        );
    }

    #[test]
    fn reports_previous_workspace_metadata_git_and_manifest_errors() {
        let mut environment = Environment::new();
        let failed_metadata = release_project("1.2.3");
        let base = initialize_git(&failed_metadata, false);
        let cargo = failed_metadata.executable(
            "cargo-failed",
            "#!/bin/sh\necho metadata denied >&2; exit 1\n",
        );
        environment.set("CARGO", cargo.as_os_str());
        assert!(
            previous_versions(&context(&failed_metadata), &base)
                .unwrap_err()
                .to_string()
                .contains("metadata denied")
        );

        for (previous_manifest, expected_error) in [
            ("not valid toml = [\n", Some("could not parse")),
            (
                "[package]\nname = \"fixture\"\nversion.workspace = false\n",
                None,
            ),
        ] {
            let project = Project::new();
            project.write(
                "Cargo.toml",
                "[workspace]\nmembers = [\"crates/fixture\"]\nresolver = \"3\"\n",
            );
            project.write("crates/fixture/Cargo.toml", previous_manifest);
            let base = initialize_git(&project, false);
            project.write(
                "crates/fixture/Cargo.toml",
                "[package]\nname = \"fixture\"\nversion = \"1.2.3\"\nedition = \"2024\"\n",
            );
            project.write("crates/fixture/src/lib.rs", "// fixture\n");
            prepare_workspace(&project, &mut environment);
            let result = previous_versions(&context(&project), &base);
            match expected_error {
                Some(expected) => {
                    let error = result.unwrap_err();
                    assert!(error.to_string().contains(expected), "{error}");
                }
                None => assert_eq!(result.unwrap(), None),
            }
        }

        let project = Project::new();
        project.write(
            "Cargo.toml",
            "[workspace]\nmembers = [\"crates/fixture\"]\nresolver = \"3\"\n",
        );
        project.write(
            "crates/fixture/Cargo.toml",
            "[package]\nname = \"fixture\"\nversion = \"1.2.3\"\nedition = \"2024\"\n",
        );
        project.write("crates/fixture/src/lib.rs", "// fixture\n");
        prepare_workspace(&project, &mut environment);
        let base = initialize_git(&project, false);
        let fake_git = project.executable(
            "git",
            &format!(
                "#!/bin/sh\n/bin/cat {}\n/bin/rm \"$0\"\n",
                shell_quote(&project.root().join("Cargo.toml"))
            ),
        );
        let fake_bin = fake_git.parent().unwrap();
        environment.set("PATH", fake_bin.as_os_str());
        assert!(previous_versions(&context(&project), &base).is_err());
    }

    #[test]
    fn reads_explicit_and_inherited_versions_from_the_base_revision() {
        let mut environment = Environment::new();
        let project = Project::new();
        project.write(
            "Cargo.toml",
            "[workspace]\nmembers = [\"crates/fixture\"]\nresolver = \"3\"\n\n[workspace.package]\nversion = \"1.2.2\"\nedition = \"2024\"\n",
        );
        project.write(
            "crates/fixture/Cargo.toml",
            "[package]\nname = \"fixture\"\nversion.workspace = true\nedition.workspace = true\n",
        );
        project.write("crates/fixture/src/lib.rs", "// fixture\n");
        prepare_workspace(&project, &mut environment);
        let base = initialize_git(&project, false);
        project.write(
            "Cargo.toml",
            "[workspace]\nmembers = [\"crates/fixture\"]\nresolver = \"3\"\n\n[workspace.package]\nversion = \"1.2.3\"\nedition = \"2024\"\n",
        );

        assert_eq!(
            previous_versions(&context(&project), &base).unwrap(),
            Some("1.2.2".to_owned())
        );
    }

    #[test]
    fn reports_invalid_previous_manifests_and_mismatched_package_versions() {
        let mut environment = Environment::new();

        let malformed = release_project("1.2.3");
        prepare_workspace(&malformed, &mut environment);
        malformed.write("Cargo.toml", "not valid toml");
        let base = initialize_git(&malformed, false);
        malformed.write(
            "Cargo.toml",
            "[package]\nname = \"fixture\"\nversion = \"1.2.3\"\nedition = \"2024\"\n",
        );
        assert!(
            previous_versions(&context(&malformed), &base)
                .unwrap_err()
                .to_string()
                .contains("could not parse previous workspace Cargo.toml")
        );

        let project = Project::new();
        project.write(
            "Cargo.toml",
            "[workspace]\nmembers = [\"first\", \"second\"]\nresolver = \"3\"\n\n[workspace.package]\nversion = \"1.2.2\"\nedition = \"2024\"\n",
        );
        project.write(
            "first/Cargo.toml",
            "[package]\nname = \"first\"\nversion = \"1.2.2\"\nedition = \"2024\"\n",
        );
        project.write("first/src/lib.rs", "// first\n");
        project.write(
            "second/Cargo.toml",
            "[package]\nname = \"second\"\nversion = \"1.2.3\"\nedition = \"2024\"\n",
        );
        project.write("second/src/lib.rs", "// second\n");
        prepare_workspace(&project, &mut environment);
        let base = initialize_git(&project, false);
        project.write(
            "Cargo.toml",
            "[workspace]\nmembers = [\"first\", \"second\"]\nresolver = \"3\"\n\n[workspace.package]\nversion = \"1.2.4\"\nedition = \"2024\"\n",
        );
        project.write(
            "first/Cargo.toml",
            "[package]\nname = \"first\"\nversion.workspace = true\nedition.workspace = true\n",
        );
        project.write(
            "second/Cargo.toml",
            "[package]\nname = \"second\"\nversion.workspace = true\nedition.workspace = true\n",
        );
        assert!(
            previous_versions(&context(&project), &base)
                .unwrap_err()
                .to_string()
                .contains("did not share one version")
        );
    }

    #[test]
    fn parses_manifest_versions_and_reports_missing_or_invalid_base_files() {
        let explicit = parse_manifest(
            "[package]\nname = \"fixture\"\nversion = \"1.2.3\"\n",
            "fixture manifest",
        )
        .unwrap();
        assert_eq!(package_version(&explicit, None), Some("1.2.3".to_owned()));

        let inherited = parse_manifest(
            "[package]\nname = \"fixture\"\nversion.workspace = true\n",
            "fixture manifest",
        )
        .unwrap();
        assert_eq!(
            package_version(&inherited, Some("1.2.4")),
            Some("1.2.4".to_owned())
        );
        assert_eq!(package_version(&inherited, None), None);
        let inherited_false = parse_manifest(
            "[package]\nname = \"fixture\"\nversion.workspace = false\n",
            "fixture manifest",
        )
        .unwrap();
        assert_eq!(package_version(&inherited_false, Some("1.2.4")), None);
        let invalid_version = parse_manifest(
            "[package]\nname = \"fixture\"\nversion = 3\n",
            "fixture manifest",
        )
        .unwrap();
        assert_eq!(package_version(&invalid_version, None), None);
        let missing_version = parse_manifest("[package]\nname = \"fixture\"\n", "fixture").unwrap();
        assert_eq!(package_version(&missing_version, Some("1.2.4")), None);
        assert!(parse_manifest("not toml", "fixture manifest").is_err());
        assert_eq!(package_version(&DocumentMut::new(), None), None);

        let mut environment = Environment::new();
        let project = Project::new();
        project.write("README.md", "fixture\n");
        prepare_workspace(&project, &mut environment);
        let base = initialize_git(&project, false);
        project.single_package("fixture", "1.2.3");
        assert_eq!(previous_versions(&context(&project), &base).unwrap(), None);

        let missing_project = Project::new();
        fs::remove_dir_all(missing_project.root()).unwrap();
        assert!(
            previous_versions(&context(&missing_project), "HEAD")
                .unwrap_err()
                .to_string()
                .contains("could not resolve project root")
        );

        let invalid_utf8 = release_project("1.2.3");
        prepare_workspace(&invalid_utf8, &mut environment);
        fs::write(invalid_utf8.root().join("Cargo.toml"), [0xff]).unwrap();
        let base = initialize_git(&invalid_utf8, false);
        invalid_utf8.write(
            "Cargo.toml",
            "[package]\nname = \"fixture\"\nversion = \"1.2.3\"\nedition = \"2024\"\n",
        );
        assert!(
            previous_versions(&context(&invalid_utf8), &base)
                .unwrap_err()
                .to_string()
                .contains("is not UTF-8")
        );
    }

    #[test]
    fn rejects_a_package_manifest_outside_the_project_root() {
        let mut environment = Environment::new();
        let project = release_project("1.2.3");
        prepare_workspace(&project, &mut environment);
        let base = initialize_git(&project, false);
        let metadata = project.write(
            "metadata.json",
            r#"{"packages":[{"name":"external","version":"1.2.3","manifest_path":"/outside/Cargo.toml"}]}"#,
        );
        let cargo = project.executable(
            "cargo-metadata",
            &format!("#!/bin/sh\ncat {}\n", shell_quote(&metadata)),
        );
        environment.set("CARGO", cargo.as_os_str());

        assert!(
            previous_versions(&context(&project), &base)
                .unwrap_err()
                .to_string()
                .contains("is outside the project root")
        );
    }

    #[test]
    fn returns_unpublished_packages_and_writes_the_pending_output() {
        let mut environment = Environment::new();
        let project = release_project("1.2.3");
        prepare_workspace(&project, &mut environment);
        let output = set_release_output(&mut environment, &project);
        let (api, server) = crate::crates_io::tests::mock_server(vec![(404, "crate not found")]);
        set_crates_io_api(&mut environment, &api);

        let result = pending_packages(&mut context(&project), "1.2.3".to_owned()).unwrap();

        assert_eq!(
            result,
            json!({"has_packages": true, "packages": ["fixture"]})
        );
        assert_eq!(fs::read_to_string(output).unwrap(), "has_packages=true\n");
        assert_eq!(server.join().unwrap().len(), 1);
    }

    #[test]
    fn validates_publication_state_before_checking_crates_io() {
        let mut environment = Environment::new();
        let empty = Project::new();
        empty.write(
            "Cargo.toml",
            "[workspace]\nmembers = []\nresolver = \"3\"\n",
        );
        prepare_workspace(&empty, &mut environment);
        assert!(
            publication_state(&context(&empty), "1.2.3")
                .unwrap_err()
                .to_string()
                .contains("no publishable packages")
        );

        let mixed = Project::new();
        mixed.write(
            "Cargo.toml",
            "[workspace]\nmembers = [\"first\", \"second\"]\nresolver = \"3\"\n",
        );
        mixed.write(
            "first/Cargo.toml",
            "[package]\nname = \"first\"\nversion = \"1.2.3\"\nedition = \"2024\"\n",
        );
        mixed.write("first/src/lib.rs", "// first\n");
        mixed.write(
            "second/Cargo.toml",
            "[package]\nname = \"second\"\nversion = \"1.2.4\"\nedition = \"2024\"\n",
        );
        mixed.write("second/src/lib.rs", "// second\n");
        prepare_workspace(&mixed, &mut environment);
        assert!(
            publication_state(&context(&mixed), "1.2.3")
                .unwrap_err()
                .to_string()
                .contains("second has version 1.2.4, expected 1.2.3")
        );
        assert!(publication_state(&context(&mixed), "invalid").is_err());

        let failed_metadata = Project::new();
        let failed_cargo = failed_metadata.executable(
            "cargo-failed",
            "#!/bin/sh\necho metadata denied >&2; exit 1\n",
        );
        environment.set("CARGO", failed_cargo.as_os_str());
        assert!(publication_state(&context(&failed_metadata), "1.2.3").is_err());

        let invalid_version = Project::new();
        let metadata = serde_json::json!({
            "packages": [{
                "name": "fixture",
                "version": "not-a-version",
                "manifest_path": invalid_version.root().join("Cargo.toml")
            }]
        });
        let cargo = invalid_version.executable(
            "cargo-metadata",
            &format!("#!/bin/sh\nprintf '%s' '{}'\n", metadata),
        );
        environment.set("CARGO", cargo.as_os_str());
        assert!(publication_state(&context(&invalid_version), "1.2.3").is_err());
    }

    #[test]
    fn reports_crates_io_errors_while_checking_publication_state() {
        let mut environment = Environment::new();
        let project = release_project("1.2.3");
        prepare_workspace(&project, &mut environment);
        let (api, server) = crate::crates_io::tests::mock_server(vec![(403, "registry denied")]);
        set_crates_io_api(&mut environment, &api);

        assert!(
            publication_state(&context(&project), "1.2.3")
                .unwrap_err()
                .to_string()
                .contains("registry denied")
        );
        server.join().unwrap();
    }

    #[test]
    fn a_dry_publish_reports_the_plan_without_acting() {
        let mut environment = Environment::new();
        let project = Project::new();
        project.write(
            "Cargo.toml",
            "[workspace]\nmembers = [\"alpha\", \"beta\"]\nresolver = \"3\"\n\n[workspace.package]\nversion = \"1.2.3\"\nedition = \"2024\"\n",
        );
        for name in ["alpha", "beta"] {
            project.write(
                format!("{name}/Cargo.toml"),
                &format!("[package]\nname = \"{name}\"\nversion.workspace = true\nedition.workspace = true\n"),
            );
            project.write(format!("{name}/src/lib.rs"), "// fixture\n");
        }
        project.write("releases.md", "# Releases\n\n## v1.2.3\n\nRelease notes.\n");
        prepare_workspace(&project, &mut environment);
        let _base = initialize_git(&project, true);
        let sha = git_ok(&project, &["rev-parse", "HEAD"]);
        let (api, server) = crate::crates_io::tests::mock_server(vec![
            (200, r#"{"versions":[{"num":"1.2.3"}]}"#),
            (404, "crate not found"),
        ]);
        set_crates_io_api(&mut environment, &api);

        let result =
            publish_release(&mut context(&project), "1.2.3".to_owned(), sha, true).unwrap();
        assert_eq!(
            result.to_string(),
            "Would release v1.2.3; nothing was changed.\nWould publish to crates.io: beta\nAlready published: alpha"
        );
        let result = serde_json::to_value(&result).unwrap();

        assert_eq!(result["dry"], true);
        assert_eq!(result["tag"], "v1.2.3");
        assert_eq!(result["published"], json!(["beta"]));
        assert_eq!(result["already_published"], json!(["alpha"]));
        assert_eq!(result["github_release"], Value::Null);
        assert!(!project.cargo_arguments().contains("publish"));
        assert!(
            !git(&project, &["rev-parse", "refs/tags/v1.2.3"])
                .status
                .success()
        );
        server.join().unwrap();
    }

    #[test]
    fn publishes_remaining_packages_tags_the_commit_and_creates_a_release() {
        let mut environment = Environment::new();
        let project = Project::new();
        project.write(
            "Cargo.toml",
            "[workspace]\nmembers = [\"alpha\", \"beta\"]\nresolver = \"3\"\n\n[workspace.package]\nversion = \"1.2.3\"\nedition = \"2024\"\n",
        );
        for name in ["alpha", "beta"] {
            project.write(
                format!("{name}/Cargo.toml"),
                &format!("[package]\nname = \"{name}\"\nversion.workspace = true\nedition.workspace = true\n"),
            );
            project.write(format!("{name}/src/lib.rs"), "// fixture\n");
        }
        project.write("releases.md", "# Releases\n\n## v1.2.3\n\nRelease notes.\n");
        prepare_workspace(&project, &mut environment);
        let _base = initialize_git(&project, true);
        let sha = git_ok(&project, &["rev-parse", "HEAD"]);
        install_gh(&project, &mut environment);
        let (api, server) = crate::crates_io::tests::mock_server(vec![
            (200, r#"{"versions":[{"num":"1.2.3"}]}"#),
            (404, "crate not found"),
        ]);
        set_crates_io_api(&mut environment, &api);

        let result =
            publish_release(&mut context(&project), "1.2.3".to_owned(), sha, false).unwrap();
        assert_eq!(
            result.to_string(),
            "Released v1.2.3: https://github.com/socketry/fixture/releases/tag/v1.2.3\nPublished to crates.io: beta\nAlready published: alpha"
        );
        let result = serde_json::to_value(&result).unwrap();

        assert_eq!(result["tag"], "v1.2.3");
        assert_eq!(result["published"], json!(["beta"]));
        assert_eq!(result["already_published"], json!(["alpha"]));
        assert_eq!(
            result["github_release"],
            "https://github.com/socketry/fixture/releases/tag/v1.2.3"
        );
        assert!(
            project
                .cargo_arguments()
                .contains("publish --workspace --locked --exclude alpha")
        );
        assert!(
            fs::read_to_string(project.root().join("gh-release-notes"))
                .unwrap()
                .contains("Release notes.")
        );
        assert_eq!(server.join().unwrap().len(), 2);
        assert!(
            git(&project, &["rev-parse", "refs/tags/v1.2.3"])
                .status
                .success()
        );
    }

    #[test]
    fn skips_cargo_publish_when_all_packages_are_already_published() {
        let mut environment = Environment::new();
        let project = release_project("1.2.3");
        prepare_workspace(&project, &mut environment);
        let sha = initialize_git(&project, true);
        install_gh(&project, &mut environment);
        let output = set_release_output(&mut environment, &project);
        let (api, server) = crate::crates_io::tests::mock_server(vec![
            (200, r#"{"versions":[{"num":"1.2.3"}]}"#),
            (200, r#"{"versions":[{"num":"1.2.3"}]}"#),
        ]);
        set_crates_io_api(&mut environment, &api);

        let pending = pending_packages(&mut context(&project), "1.2.3".to_owned()).unwrap();
        assert_eq!(pending, json!({"has_packages": false, "packages": []}));
        assert_eq!(fs::read_to_string(output).unwrap(), "has_packages=false\n");

        let result = publish_release(
            &mut context(&project),
            "1.2.3".to_owned(),
            sha.clone(),
            false,
        )
        .unwrap();
        assert!(
            result
                .to_string()
                .ends_with("\nPublished to crates.io: none\nAlready published: fixture"),
            "{result}"
        );
        let result = serde_json::to_value(&result).unwrap();

        assert_eq!(result["published"], json!([]));
        assert_eq!(result["already_published"], json!(["fixture"]));
        assert!(!project.cargo_arguments().contains("publish --workspace"));
        create_release_tag(&context(&project), "v1.2.3", &sha).unwrap();
        assert!(
            create_release_tag(&context(&project), "v1.2.3", "different-sha")
                .unwrap_err()
                .to_string()
                .contains("already exists at a different commit")
        );
        assert_eq!(server.join().unwrap().len(), 2);
    }

    #[test]
    fn reports_release_publish_and_git_failures() {
        let mut environment = Environment::new();
        let project = release_project("1.2.3");
        prepare_workspace(&project, &mut environment);
        let sha = initialize_git(&project, false);
        assert!(
            publish_release(
                &mut context(&project),
                "invalid".to_owned(),
                sha.clone(),
                false
            )
            .is_err()
        );
        let (api, server) = crate::crates_io::tests::mock_server(vec![(404, "crate not found")]);
        set_crates_io_api(&mut environment, &api);
        environment.set("BAKE_TEST_CARGO_FAILURE", "publish");
        assert!(
            publish_release(
                &mut context(&project),
                "1.2.3".to_owned(),
                sha.clone(),
                false
            )
            .is_err()
        );
        server.join().unwrap();

        assert!(
            publish_release(
                &mut context(&project),
                "1.2.3".to_owned(),
                "".to_owned(),
                false
            )
            .is_err()
        );
        assert!(run_git(&context(&project), &["not-a-git-command".to_owned()]).is_err());
    }

    #[test]
    fn explains_a_tag_push_refused_for_changed_workflows() {
        let refused = Error::new(
            "git push origin refs/tags/v1.2.3 failed: ! [remote rejected] v1.2.3 -> v1.2.3 (refusing to allow a GitHub App to create or update workflow `.github/workflows/test.yml` without `workflows` permission)",
        );
        let explained = explain_tag_push_failure(refused, "v1.2.3", "abc123").to_string();
        assert!(
            explained.contains("the packages are published"),
            "{explained}"
        );
        assert!(
            explained.contains(
                "git tag -a v1.2.3 abc123 -m \"Release v1.2.3\" && git push origin v1.2.3"
            )
        );
        assert!(explained.contains("without `workflows` permission"));

        let older = Error::new(
            "refusing to allow a GitHub App to create or update workflow without workflows permission",
        );
        assert!(
            explain_tag_push_failure(older, "v1.2.3", "abc123")
                .to_string()
                .contains("re-run this job")
        );

        let other = Error::new("git push origin refs/tags/v1.2.3 failed: network unreachable");
        assert_eq!(
            explain_tag_push_failure(other, "v1.2.3", "abc123").to_string(),
            "git push origin refs/tags/v1.2.3 failed: network unreachable"
        );
    }

    #[test]
    fn reports_a_failed_tag_push() {
        let _environment = Environment::new();
        let project = release_project("1.2.3");
        let sha = initialize_git(&project, false);

        assert!(
            create_release_tag(&context(&project), "v1.2.3", &sha)
                .unwrap_err()
                .to_string()
                .contains("git push origin refs/tags/v1.2.3 failed")
        );
    }

    #[test]
    fn propagates_tag_creation_errors_from_release_publishing() {
        let mut environment = Environment::new();
        let project = release_project("1.2.3");
        prepare_workspace(&project, &mut environment);
        let sha = initialize_git(&project, false);
        let (api, server) =
            crate::crates_io::tests::mock_server(vec![(200, r#"{"versions":[{"num":"1.2.3"}]}"#)]);
        set_crates_io_api(&mut environment, &api);

        assert!(
            publish_release(&mut context(&project), "1.2.3".to_owned(), sha, false)
                .unwrap_err()
                .to_string()
                .contains("git push origin refs/tags/v1.2.3 failed")
        );
        server.join().unwrap();
    }

    #[test]
    fn propagates_errors_while_configuring_or_creating_the_tag() {
        let mut environment = Environment::new();
        let project = Project::new();
        project.executable(
            "git",
            "#!/bin/sh\nif [ \"$1\" = rev-list ]; then exit 1; fi\nif [ \"$*\" = \"$BAKE_TEST_GIT_FAILURE\" ]; then echo rejected >&2; exit 7; fi\nexit 0\n",
        );
        environment.prepend_path(&project.root().join("bin"));
        let context = context(&project);

        for command in [
            "config user.name github-actions[bot]",
            "config user.email 41898282+github-actions[bot]@users.noreply.github.com",
            "tag -a v1.2.3 deadbeef -m Release v1.2.3",
        ] {
            environment.set("BAKE_TEST_GIT_FAILURE", command);
            assert!(create_release_tag(&context, "v1.2.3", "deadbeef").is_err());
        }
    }

    #[test]
    fn reports_git_process_launch_failures_during_tagging() {
        let mut environment = Environment::new();
        let missing_git = release_project("1.2.3");
        let sha = initialize_git(&missing_git, false);
        environment.set("PATH", missing_git.root().as_os_str());
        assert!(create_release_tag(&context(&missing_git), "v1.2.3", &sha).is_err());

        let original_path = environment.original("PATH").unwrap();
        environment.set("PATH", original_path);
        let project = release_project("1.2.3");
        let sha = initialize_git(&project, false);
        let fake_git = project.executable(
            "git",
            &format!(
                "#!/bin/sh\nif [ \"$1\" = rev-list ]; then printf '%s' '{}'; /bin/rm \"$0\"; exit 0; fi\nexit 0\n",
                sha
            ),
        );
        environment.set("PATH", fake_git.parent().unwrap().as_os_str());
        assert!(create_release_tag(&context(&project), "v1.2.3", &sha).is_err());
    }

    #[test]
    fn propagates_github_release_creation_failures() {
        let mut environment = Environment::new();
        let project = release_project("1.2.3");
        prepare_workspace(&project, &mut environment);
        let sha = initialize_git(&project, true);
        project.executable(
            "gh",
            "#!/bin/sh\nif [ \"$1 $2\" = 'release view' ]; then echo 'release not found' >&2; exit 1; fi\necho 'release creation denied' >&2; exit 1\n",
        );
        environment.prepend_path(&project.root().join("bin"));
        let (api, server) =
            crate::crates_io::tests::mock_server(vec![(200, r#"{"versions":[{"num":"1.2.3"}]}"#)]);
        set_crates_io_api(&mut environment, &api);

        assert!(
            publish_release(&mut context(&project), "1.2.3".to_owned(), sha, false)
                .unwrap_err()
                .to_string()
                .contains("GitHub release creation failed")
        );
        server.join().unwrap();
    }
}

#[cfg(test)]
mod push_tests {
    use super::push_arguments;
    use std::io::Write;
    use std::process::{Command, Stdio};

    fn arguments(variables: &[(&str, &str)]) -> Vec<String> {
        push_arguments("refs/tags/v1.2.3", |name| {
            variables
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| (*value).into())
        })
    }

    fn fill(configuration: &[String], host: &str) -> String {
        let mut fill = Command::new("git")
            .args(configuration)
            .args(["credential", "fill"])
            .env("GH_TOKEN", "sentinel-7f3a9c")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_ASKPASS", "")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        fill.stdin
            .take()
            .unwrap()
            .write_all(format!("protocol=https\nhost={host}\n\n").as_bytes())
            .unwrap();
        String::from_utf8(fill.wait_with_output().unwrap().stdout).unwrap()
    }

    #[test]
    fn pushes_use_the_job_token_only_in_github_actions() {
        let plain = ["push", "origin", "refs/tags/v1.2.3"]
            .map(str::to_owned)
            .to_vec();
        assert_eq!(arguments(&[]), plain);
        assert_eq!(
            arguments(&[("GH_TOKEN", "sentinel-7f3a9c")]),
            plain,
            "a local token leaves the user's own credentials alone"
        );
        assert_eq!(
            arguments(&[("GITHUB_ACTIONS", "true"), ("GH_TOKEN", "")]),
            plain
        );

        let authenticated =
            arguments(&[("GITHUB_ACTIONS", "true"), ("GH_TOKEN", "sentinel-7f3a9c")]);
        assert_eq!(authenticated[4..], plain);
        assert!(
            authenticated
                .iter()
                .all(|argument| !argument.contains("sentinel-7f3a9c")),
            "the token stays out of the arguments"
        );
        assert!(authenticated[1].starts_with("credential.https://github.com.helper="));

        // Git obtains the token through the helper, for the GitHub server only.
        let output = fill(&authenticated[..4], "github.com");
        assert!(output.contains("username=x-access-token\n"), "{output}");
        assert!(output.contains("password=sentinel-7f3a9c\n"), "{output}");
        assert!(!fill(&authenticated[..4], "example.com").contains("sentinel-7f3a9c"));

        let enterprise = arguments(&[
            ("GITHUB_ACTIONS", "true"),
            ("GH_TOKEN", "x"),
            ("GITHUB_SERVER_URL", "https://git.example.com/"),
        ]);
        assert!(enterprise[1].starts_with("credential.https://git.example.com.helper="));
        let empty_server = arguments(&[
            ("GITHUB_ACTIONS", "true"),
            ("GH_TOKEN", "x"),
            ("GITHUB_SERVER_URL", ""),
        ]);
        assert!(empty_server[1].starts_with("credential.https://github.com.helper="));
    }

    #[test]
    fn workflows_pin_the_cargo_bake_launcher() {
        crate::version_support::Version::parse(crate::BAKE_LAUNCHER_VERSION).unwrap();
        for template in [
            include_str!("publish.yml"),
            include_str!("release-artifacts.yml"),
        ] {
            assert!(!template.contains("cargo install bake"));
            assert!(!template.contains("cargo install cargo-bake --locked"));
            assert!(
                template.contains("cargo install cargo-bake --version __BAKE_VERSION__ --locked")
            );
        }
    }
}
