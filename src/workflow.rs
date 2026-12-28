// Released under the MIT License.
// Copyright, 2026, by Samuel Williams.

use bake::{Context, Error, Result, Value};
use serde_json::json;
use std::fmt;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Output;
use toml_edit::{DocumentMut, Item, TableLike};

use crate::cargo_support::{WorkspacePackage, run_cargo_arguments, workspace_packages};
use crate::crates_io::Status;
use crate::version_support::{Version, workspace_version};

/// Detect whether the checked-out commit raises the workspace version, which makes it a release, and validate the release.
///
/// The version is compared with `--base`, by default the checked-out commit's first parent: the target branch for a pull request's merge candidate, the change ahead of it in a merge queue, or the previous commit on the branch for a merged commit. Of the packages that are publishable now and exist at the base, only those that the base could already publish are compared, or all of them when it could publish none, so making a package publishable at the workspace's version does not by itself make a release. A commit with no parent, or whose base has none of the packages, is compared with 0.0.0, so a new code base's 0.0.0 is never a release. A lower version fails, and an unchanged one is not a release. A release needs a `releases.md` heading for its tag and the notes generated from the branch's history, and its tag may already exist only at `--sha`, the commit it will name. Writes the `release` and `version` GitHub outputs.
#[bake::task(name = "cargo:release:detect")]
pub fn detect_release(
    context: &mut Context,
    #[bake(default = "")] base: String,
    sha: String,
) -> Result<Value> {
    validate_revision(&sha)?;
    let base = if base.is_empty() {
        first_parent(context, "HEAD")?
    } else {
        validate_revision(&base)?;
        Some(commit_id(context, &base)?)
    };
    let current = workspace_version(context)?;
    let Some(version) = raised_version(context, current, base.as_deref())? else {
        return append_release_outputs(false, "", append_github_output);
    };
    let version = version.to_string();
    let tag = crate::release_tag(context, &version)?;

    if !crate::release::contains_release_heading(
        &std::fs::read_to_string(context.root().join("releases.md"))
            .map_err(|error| Error::new(format!("could not read releases.md: {error}")))?,
        &tag,
    ) {
        return Err(Error::new(format!(
            "the workspace version rises to {version}, so releases.md must contain a '## {tag}' heading"
        )));
    }

    let sha = commit_id(context, &sha)?;
    if tagged_commit(context, &tag)?.is_some_and(|tagged| tagged != sha) {
        return Err(Error::new(format!(
            "tag {tag} already exists at a different commit"
        )));
    }

    // The committed notes must be those generated from the history of the
    // checked-out candidate's first parent, the target branch, which catches
    // hand edits and changes merged after the release was prepared.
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

    append_release_outputs(true, &version, append_github_output)
}

/// `current` when it is higher than the shared version at `base` of the packages compared that `base` could publish (of all of them, when it could publish none), or than 0.0.0 when there is no base or the base has none of the packages; `None` when it is unchanged. A lower version is an error.
fn raised_version(
    context: &Context,
    current: Version,
    base: Option<&str>,
) -> Result<Option<Version>> {
    let previous = match base {
        Some(base) => previous_versions(context, base)?
            .map(|previous| Version::parse(&previous))
            .transpose()?,
        None => None,
    }
    .unwrap_or(Version::ZERO);
    if current < previous {
        return Err(Error::new(format!(
            "workspace version {current} is lower than previous version {previous}"
        )));
    }
    Ok((current > previous).then_some(current))
}

/// The version that commit `sha` releases: its shared workspace version, when that is higher than its first parent's.
pub(crate) fn release_commit_version(context: &Context, sha: &str) -> Result<Option<Version>> {
    let Some(version) = previous_versions(context, sha)? else {
        return Ok(None);
    };
    let parent = first_parent(context, sha)?;
    raised_version(context, Version::parse(&version)?, parent.as_deref())
}

/// A revision passed to Git, which must not be read as an option.
fn validate_revision(revision: &str) -> Result<()> {
    if revision.is_empty() || revision.starts_with('-') || revision.chars().any(char::is_control) {
        return Err(Error::new(format!(
            "revision {revision:?} must be a nonempty Git revision that does not start with '-'"
        )));
    }
    Ok(())
}

/// A full commit ID, as GitHub reports it, so that the checks name exactly one commit.
pub(crate) fn validate_commit_id(sha: &str) -> Result<()> {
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

fn git(context: &Context, arguments: &[&str]) -> Result<Output> {
    context
        .command("git")
        .args(arguments)
        .output()
        .map_err(|error| Error::new(format!("could not run git: {error}")))
}

/// Resolve a revision with `git rev-parse --verify --quiet`: `Some` when it names an object, `None` when it names none.
fn resolve(context: &Context, revision: &str) -> Result<Option<String>> {
    let output = git(context, &["rev-parse", "--verify", "--quiet", revision])?;
    match output.status.code() {
        Some(0) => Ok(Some(
            String::from_utf8_lossy(&output.stdout).trim().to_owned(),
        )),
        Some(1) => Ok(None),
        _ => Err(Error::new(format!(
            "could not resolve {revision}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ))),
    }
}

fn commit_id(context: &Context, revision: &str) -> Result<String> {
    resolve(context, &format!("{revision}^{{commit}}"))?
        .ok_or_else(|| Error::new(format!("{revision} is not a commit")))
}

/// The first parent of `revision`, or `None` for a root commit. A shallow clone is refused: it can lack the parent, which would make any commit look like a code base's first release.
fn first_parent(context: &Context, revision: &str) -> Result<Option<String>> {
    let shallow = git(context, &["rev-parse", "--is-shallow-repository"])?;
    if !shallow.status.success() {
        return Err(Error::new(format!(
            "could not check whether the clone is shallow: {}",
            String::from_utf8_lossy(&shallow.stderr).trim()
        )));
    }
    if String::from_utf8_lossy(&shallow.stdout).trim() == "true" {
        return Err(Error::new(format!(
            "the clone is shallow, so the parent of {revision} may be missing and it could look like a first release; fetch the whole history with `git fetch --unshallow`, or check out with `fetch-depth: 0`"
        )));
    }
    resolve(context, &format!("{revision}^1^{{commit}}"))
}

/// The commit that a release tag names, or `None` when the tag does not exist.
pub(crate) fn tagged_commit(context: &Context, tag: &str) -> Result<Option<String>> {
    resolve(context, &format!("refs/tags/{tag}^{{commit}}"))
}

/// Require `sha` on the first-parent history of `remote`, the branch as fetched: the commits merged to the branch, never one only reachable through a merged branch.
pub(crate) fn require_first_parent(
    context: &Context,
    sha: &str,
    remote: &str,
    branch: &str,
) -> Result<()> {
    let output = git(context, &["rev-list", "--first-parent", remote])?;
    if !output.status.success() {
        return Err(Error::new(format!(
            "could not read the history of {remote}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    if String::from_utf8_lossy(&output.stdout)
        .lines()
        .any(|commit| commit == sha)
    {
        Ok(())
    } else {
        Err(Error::new(format!(
            "commit {sha} is not on the first-parent history of {branch}, so it was not merged to {branch}"
        )))
    }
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

/// Check, before anything is published, that the checked-out commit `--sha` can be released from `--branch` and tagged by the workflow's token.
///
/// The commit must be on the branch's first-parent history, fetched again now, and raise the workspace version to `--version`. Unless its tag already names it, its `.github/workflows` must match the branch tip's, because GitHub refuses the workflow's token a tag on a commit whose workflow files differ; the error gives the commands to tag it by hand. Every package still to publish must already be on crates.io, because trusted publishing cannot create a crate; the error says to run `cargo:bootstrap`. Writes the `has_packages` GitHub output.
#[bake::task(name = "cargo:release:check")]
pub fn check_release(
    context: &mut Context,
    version: String,
    sha: String,
    #[bake(default = "main")] branch: String,
) -> Result<Value> {
    let checked = check(context, &version, &sha, &branch)?;
    checked.require_registered(&sha)?;
    let has_packages = !checked.state.pending.is_empty();
    append_github_output("has_packages", if has_packages { "true" } else { "false" })?;

    Ok(json!({
        "tag": checked.tag,
        "tagged": checked.tagged,
        "has_packages": has_packages,
        "packages": names(&checked.state.pending),
    }))
}

/// Publish remaining workspace packages, create the release tag, and sync the GitHub Release, after the checks of `cargo:release:check`.
///
/// With `--dry`, report what it would do without publishing, tagging, or
/// changing the GitHub Release: the same report, marked `dry`, with the
/// packages it would publish and no release URL.
#[bake::task(name = "cargo:release:publish", text)]
pub fn publish_release(
    context: &mut Context,
    version: String,
    sha: String,
    #[bake(default = "main")] branch: String,
    #[bake(default = false)] dry: bool,
) -> Result<Publication> {
    let checked = check(context, &version, &sha, &branch)?;
    checked.require_registered(&sha)?;
    if dry {
        return Ok(Publication {
            dry: true,
            tag: checked.tag,
            published: names(&checked.state.pending),
            already_published: names(&checked.state.published),
            github_release: None,
        });
    }
    let published_packages = upload(context, &checked.state, &version)?;

    if !checked.tagged {
        create_release_tag(context, &checked.tag, &sha)?;
        tracing::info!(tag = checked.tag, sha, "Pushed the release tag");
    }
    let url = crate::releases::github::release(
        context,
        checked.tag.clone(),
        PathBuf::from("releases.md"),
        false,
    )?;

    Ok(Publication {
        dry: false,
        tag: checked.tag,
        published: published_packages,
        already_published: names(&checked.state.published),
        github_release: Some(url),
    })
}

/// Publish the packages of a release that includes a package not yet on crates.io, using an owner's token, then register the trusted publisher of each new package.
///
/// Called by `cargo:bootstrap`, from a checkout of the merged release commit, after the same checks as `cargo:release:check` except that new packages are allowed. Every package still to publish is uploaded, in dependency order, because a new package may depend on the new version of one that already exists. Only new packages get a trusted publisher: those already on crates.io keep theirs.
pub(crate) fn bootstrap_release(
    context: &Context,
    branch: &str,
    workflow: &str,
    environment: &str,
) -> Result<Value> {
    let version = workspace_version(context)?.to_string();
    let sha = commit_id(context, "HEAD")?;
    let checked = check(context, &version, &sha, branch)?;
    let start = format!("gh workflow run {workflow} --ref {branch} -f sha={sha}");
    if checked.state.new.is_empty() {
        return Err(Error::new(format!(
            "every package of {} is already on crates.io, so the publish workflow can release it: start its publish run with `{start}`, or re-run the failed one. When its crates.io authentication fails, register the missing trusted publisher with `cargo bake cargo:trusted-publishing:configure PACKAGE` and an owner's token",
            checked.tag
        )));
    }
    let repository = crate::github::Repository::from_origin(context)?;
    for package in &checked.state.new {
        crate::crates_io::validate_trusted_publisher_inputs(package, workflow, environment)?;
    }
    let published = upload(context, &checked.state, &version).map_err(|error| {
        Error::new(format!(
            "crates.io publication failed: {error}; packages uploaded before the failure stay published. Once the cause is fixed, run `cargo bake cargo:bootstrap` again while a new package is still missing; register each new package that was uploaded, of {}, with `cargo bake cargo:trusted-publishing:configure PACKAGE`",
            checked.state.new.join(", ")
        ))
    })?;

    let mut publishers = Vec::new();
    for package in &checked.state.new {
        let configuration =
            crate::crates_io::configure_trusted_publisher(package, &repository, workflow, environment)
                .map_err(|error| {
                    Error::new(format!(
                        "{package} was published, but trusted publisher setup failed: {error}; run `cargo bake cargo:trusted-publishing:configure {package}`, then start the publish run with `{start}`"
                    ))
                })?;
        publishers.push(configuration);
    }

    Ok(json!({
        "tag": checked.tag,
        "published": published,
        "trusted_publishers": publishers,
        "trusted_publishing_only": false,
        "next": format!(
            "Start the publish run with `{start}`, or re-run its failed run: it finds nothing left to publish, tags {} and creates its GitHub Release. When it has, run cargo:trusted-publishing:require PACKAGE --required true for {}.",
            checked.tag,
            checked.state.new.join(", ")
        ),
    }))
}

/// Upload the pending packages with `cargo publish --workspace`, which orders them by their dependencies, and name them.
fn upload(context: &Context, state: &PublicationState, version: &str) -> Result<Vec<String>> {
    if state.pending.is_empty() {
        return Ok(Vec::new());
    }
    let mut arguments = vec![
        "publish".to_owned(),
        "--workspace".to_owned(),
        "--locked".to_owned(),
    ];
    for package in &state.published {
        arguments.extend(["--exclude".to_owned(), package.name.clone()]);
    }
    run_cargo_arguments(context, &arguments)?;
    let published = names(&state.pending);
    tracing::info!(packages = ?published, version, "Published to crates.io");
    Ok(published)
}

fn names(packages: &[WorkspacePackage]) -> Vec<String> {
    packages
        .iter()
        .map(|package| package.name.clone())
        .collect()
}

/// What the release checks found.
struct Checked {
    tag: String,
    /// Whether the tag already names the release commit, so it is not pushed again.
    tagged: bool,
    state: PublicationState,
}

impl Checked {
    /// Fail before anything is published when a package is not yet on crates.io, which trusted publishing cannot create.
    fn require_registered(&self, sha: &str) -> Result<()> {
        if self.state.new.is_empty() {
            return Ok(());
        }
        Err(Error::new(format!(
            "{} not on crates.io yet, and trusted publishing cannot create a crate, so nothing was published. From a checkout of {sha} (`git fetch origin && git switch --detach {sha}`), run `cargo bake cargo:bootstrap` with a crates.io owner's token in CARGO_REGISTRY_TOKEN: it publishes this release's packages and registers this workflow as their trusted publisher. Then re-run this run, which tags {} and creates its GitHub Release.",
            match self.state.new.as_slice() {
                [package] => format!("{package} is"),
                packages => format!("{} are", packages.join(", ")),
            },
            self.tag
        )))
    }
}

/// The checks shared by `cargo:release:check`, `cargo:release:publish`, and `cargo:bootstrap`, in the order that touches crates.io last.
fn check(context: &Context, version: &str, sha: &str, branch: &str) -> Result<Checked> {
    validate_commit_id(sha)?;
    crate::github::validate_branch(branch)?;
    let expected = Version::parse(version)?;
    if expected == Version::ZERO {
        return Err(Error::new(
            "version 0.0.0 is where a new code base starts and is never released; release a higher version",
        ));
    }
    let head = commit_id(context, "HEAD")?;
    if head != sha {
        return Err(Error::new(format!(
            "the checked-out commit is {head}, not the release commit {sha}"
        )));
    }
    let tag = crate::release_tag(context, version)?;

    fetch_branch(context, branch)?;
    let remote = format!("refs/remotes/origin/{branch}");
    require_first_parent(context, sha, &remote, branch)?;
    if release_commit_version(context, sha)? != Some(expected) {
        return Err(Error::new(format!(
            "commit {sha} does not raise the workspace version to {version}, so it is not the release commit for {tag}"
        )));
    }
    let tagged = match tagged_commit(context, &tag)? {
        Some(tagged) if tagged == sha => true,
        Some(_) => {
            return Err(Error::new(format!(
                "tag {tag} already exists at a different commit"
            )));
        }
        None => false,
    };
    if !tagged {
        require_matching_workflows(context, sha, &remote, branch, &tag)?;
    }

    let state = publication_state(context, version)?;
    Ok(Checked { tag, tagged, state })
}

/// GitHub refuses the workflow's token a tag on a commit whose workflow files differ from the default branch's (#59), so fail before publishing rather than leave a release published but untagged.
fn require_matching_workflows(
    context: &Context,
    sha: &str,
    remote: &str,
    branch: &str,
    tag: &str,
) -> Result<()> {
    let released = resolve(context, &format!("{sha}:.github/workflows"))?;
    let tip = resolve(context, &format!("{remote}:.github/workflows"))?;
    if released == tip {
        return Ok(());
    }
    Err(Error::new(format!(
        "the workflow files of {sha} differ from those of {branch}'s tip, so GitHub would refuse the publish workflow's token the {tag} tag; stopped before publishing. Tag the commit yourself with `git tag -a {tag} {sha} -m \"Release {tag}\" && git push origin {tag}`, then re-run the publish run, which keeps a tag that names this commit; or re-run it once {branch}'s workflow files match this commit's again"
    )))
}

/// Fetch the branch again, so that the checks see its tip as it is now rather than when the job started.
fn fetch_branch(context: &Context, branch: &str) -> Result<()> {
    let refspec = format!("+refs/heads/{branch}:refs/remotes/origin/{branch}");
    let arguments = authenticated_arguments(
        ["fetch", "--quiet", "--no-tags", "origin", refspec.as_str()]
            .map(str::to_owned)
            .to_vec(),
        |name| std::env::var_os(name),
    );
    run_git_as(context, &arguments, &format!("fetch origin {branch}"))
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

/// The workspace packages whose version is still to be published, those already published, and the names of the pending ones that are not on crates.io at all.
#[cfg_attr(test, derive(Debug))]
struct PublicationState {
    pending: Vec<WorkspacePackage>,
    published: Vec<WorkspacePackage>,
    new: Vec<String>,
}

fn publication_state(context: &Context, version: &str) -> Result<PublicationState> {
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

    let mut state = PublicationState {
        pending: Vec::new(),
        published: Vec::new(),
        new: Vec::new(),
    };
    for package in packages {
        match crate::crates_io::status(&package.name, version)? {
            Status::Published => state.published.push(package),
            Status::Unpublished => state.pending.push(package),
            Status::Unregistered => {
                state.new.push(package.name.clone());
                state.pending.push(package);
            }
        }
    }

    Ok(state)
}

pub(crate) fn previous_versions(context: &Context, base: &str) -> Result<Option<String>> {
    let root = context
        .root()
        .canonicalize()
        .map_err(|error| Error::new(format!("could not resolve project root: {error}")))?;
    let Some(root_source) = revision_file(context, base, Path::new("Cargo.toml"))? else {
        return Ok(None);
    };
    let root_document = parse_manifest(&root_source, "previous workspace Cargo.toml")?;
    // Cargo also accepts `workspace` and `workspace.package` as inline tables.
    let previous_workspace_package = root_document
        .get("workspace")
        .and_then(Item::as_table_like)
        .and_then(|workspace| workspace.get("package"))
        .and_then(Item::as_table_like);
    let previous_workspace_version = previous_workspace_package
        .and_then(|package| package.get("version"))
        .and_then(Item::as_str)
        .map(str::to_owned);

    // The packages that the base could publish carry its released version. When it could publish none of them, all are compared, so that the version keeps an anchor.
    let mut versions = Vec::new();
    let mut publishable_versions = Vec::new();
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
            if publishable(&document, previous_workspace_package) {
                publishable_versions.push(version.clone());
            }
            versions.push(version);
        }
    }
    if !publishable_versions.is_empty() {
        versions = publishable_versions;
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

    if inherits_workspace(version) {
        return workspace_version.map(str::to_owned);
    }

    None
}

/// Whether a manifest lets its package publish to crates.io, read as `cargo metadata` reads `publish`: absent or `true` allows it, `false` does not, a list of registries must name `crates-io`, and `publish.workspace = true` takes `[workspace.package]`'s setting. When `workspace_package` is `None`, an inherited setting counts as publishable.
fn publishable(document: &DocumentMut, workspace_package: Option<&dyn TableLike>) -> bool {
    let Some(mut publish) = document
        .get("package")
        .and_then(Item::as_table_like)
        .and_then(|package| package.get("publish"))
    else {
        return true;
    };
    if inherits_workspace(publish) {
        match workspace_package.and_then(|package| package.get("publish")) {
            Some(inherited) => publish = inherited,
            None => return true,
        }
    }
    if let Some(publish) = publish.as_bool() {
        return publish;
    }
    match publish.as_array() {
        Some(registries) => registries
            .iter()
            .any(|registry| registry.as_str() == Some("crates-io")),
        None => true,
    }
}

/// Whether a manifest field is `{ workspace = true }`, taking its value from `[workspace.package]`.
fn inherits_workspace(field: &Item) -> bool {
    match field.as_table_like() {
        Some(table) => table.get("workspace").and_then(Item::as_bool) == Some(true),
        None => false,
    }
}

fn create_release_tag(context: &Context, tag: &str, sha: &str) -> Result<()> {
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

    let reference = format!("refs/tags/{tag}");
    let arguments = authenticated_arguments(
        ["push", "origin", reference.as_str()]
            .map(str::to_owned)
            .to_vec(),
        |name| std::env::var_os(name),
    );
    // Name the push without the credential configuration, which only adds noise.
    run_git_as(context, &arguments, &format!("push origin {reference}"))
        .map_err(|error| explain_tag_push_failure(error, tag, sha))
}

/// Explain the one tag push failure the workflow cannot fix itself (#59):
/// GitHub refuses a tag whose commit has workflow files that differ from the
/// default branch's, because the Actions token never has the `workflows`
/// permission. The release checks fail before publishing when they differ,
/// so this happens only when the branch's workflow files changed while the
/// packages were being published. The release is finished by pushing the tag
/// with another credential and re-running.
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

/// Prefix a fetch or push with credentials. In GitHub Actions, generated workflows check out without persisting credentials, so a nonempty `GH_TOKEN` authenticates through a credential helper scoped to the workflow's GitHub server, which reads the token from the environment and keeps it out of command arguments. Elsewhere, the user's own git credentials apply.
fn authenticated_arguments(
    operation: Vec<String>,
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
    arguments.extend(operation);
    arguments
}

fn run_git(context: &Context, arguments: &[String]) -> Result<()> {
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
        assert!(
            output.status.success(),
            "git {arguments:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    }

    fn initialize_git(project: &Project, remote: bool) -> String {
        project.write(
            ".gitignore",
            "/bin/\n/origin.git/\n/cargo-arguments.log\n/github-output\n/gh-release-notes\n/target/\n",
        );
        git_ok(project, &["init", "--quiet", "--initial-branch", "main"]);
        git_ok(project, &["config", "user.name", "Test User"]);
        git_ok(project, &["config", "user.email", "test@example.com"]);
        git_ok(project, &["add", "-A"]);
        git_ok(project, &["commit", "--quiet", "-m", "fixture"]);

        if remote {
            let origin = project.root().join("origin.git");
            git_ok(
                project,
                &["init", "--bare", "--quiet", origin.to_str().unwrap()],
            );
            git_ok(
                project,
                &["remote", "add", "origin", origin.to_str().unwrap()],
            );
        }

        git_ok(project, &["rev-parse", "HEAD"])
    }

    fn commit(project: &Project) -> String {
        commit_message(project, "Bump patch version.")
    }

    fn commit_message(project: &Project, message: &str) -> String {
        git_ok(project, &["add", "-A"]);
        git_ok(
            project,
            &["commit", "--quiet", "--allow-empty", "-m", message],
        );
        git_ok(project, &["rev-parse", "HEAD"])
    }

    fn push_main(project: &Project) {
        git_ok(
            project,
            &[
                "push",
                "--quiet",
                "--force",
                "origin",
                "HEAD:refs/heads/main",
            ],
        );
    }

    fn workspace_at(project: &Project, version: &str) {
        project.write(
            "Cargo.toml",
            &format!("[workspace]\nmembers = [\"alpha\", \"beta\"]\nresolver = \"3\"\n\n[workspace.package]\nversion = \"{version}\"\nedition = \"2024\"\n"),
        );
        for name in ["alpha", "beta"] {
            project.write(
                format!("{name}/Cargo.toml"),
                &format!("[package]\nname = \"{name}\"\nversion.workspace = true\nedition.workspace = true\n"),
            );
            project.write(format!("{name}/src/lib.rs"), "// fixture\n");
        }
    }

    /// A checkout whose `origin/main` ends with the release commit that raises the `alpha` and `beta` workspace from 1.2.2 to 1.2.3, and the parent it raised it from.
    struct Released {
        project: Project,
        parent: String,
        sha: String,
    }

    fn released(environment: &mut Environment) -> Released {
        let project = Project::new();
        workspace_at(&project, "1.2.2");
        project.write("releases.md", "# Releases\n");
        prepare_workspace(&project, environment);
        let parent = initialize_git(&project, true);
        workspace_at(&project, "1.2.3");
        prepare_notes(&project, "v1.2.3");
        let sha = commit(&project);
        push_main(&project);
        environment.remove("GITHUB_OUTPUT");
        environment.remove("GITHUB_ACTIONS");
        Released {
            project,
            parent,
            sha,
        }
    }

    fn versions(published: &[&str]) -> (u16, &'static str) {
        let body = format!(
            r#"{{"versions":[{}]}}"#,
            published
                .iter()
                .map(|version| format!(r#"{{"num":"{version}"}}"#))
                .collect::<Vec<_>>()
                .join(",")
        );
        (200, Box::leak(body.into_boxed_str()))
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

    /// Report the origin remote as a GitHub repository while fetching from and pushing to the local one.
    fn github_origin(project: &Project, environment: &mut Environment) {
        let real_git = std::env::split_paths(&environment.original("PATH").unwrap_or_default())
            .map(|directory| directory.join("git"))
            .find(|candidate| candidate.is_file())
            .unwrap();
        project.executable(
            "git",
            &format!(
                "#!/bin/sh\nif [ \"$1 $2 $3\" = 'remote get-url origin' ]; then echo https://github.com/socketry/fixture.git; exit 0; fi\nexec {} \"$@\"\n",
                shell_quote(&real_git)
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
                "cargo:release:check",
                "cargo:release:publish",
            ]
            .contains(&task.name())
            {
                registry.register(task).unwrap();
            }
        }
        registry
    }

    fn set_crates_io_api(environment: &mut Environment, api: &str) {
        environment.set("BAKE_TEST_CRATES_IO_API", api);
    }

    /// A crates.io address that refuses connections, for checks that must fail before asking it anything.
    fn unreachable_crates_io(environment: &mut Environment) {
        set_crates_io_api(environment, "http://127.0.0.1:9/api/v1");
    }

    fn detect(project: &Project, base: &str, sha: &str) -> Result<Value> {
        detect_release(&mut context(project), base.to_owned(), sha.to_owned())
    }

    fn check(project: &Project, version: &str, sha: &str, branch: &str) -> Result<Value> {
        check_release(
            &mut context(project),
            version.to_owned(),
            sha.to_owned(),
            branch.to_owned(),
        )
    }

    fn publish(project: &Project, version: &str, sha: &str, dry: bool) -> Result<Publication> {
        publish_release(
            &mut context(project),
            version.to_owned(),
            sha.to_owned(),
            "main".to_owned(),
            dry,
        )
    }

    #[test]
    fn registered_publish_tasks_dispatch_to_their_handlers() {
        let project = Project::new();
        let run = |arguments: &[&str]| {
            workflow_registry()
                .run_arguments(
                    project.root(),
                    &arguments
                        .iter()
                        .map(|argument| (*argument).to_owned())
                        .collect::<Vec<_>>(),
                )
                .unwrap_err()
                .to_string()
        };

        assert!(run(&["cargo:release:detect", "--sha", ""]).contains("nonempty Git revision"));
        assert!(
            run(&["cargo:release:check", "--version", "0.1.0", "--sha", ""])
                .contains("full lower-case commit ID")
        );
        assert!(
            run(&["cargo:release:publish", "--version", "0.1.0", "--sha", ""])
                .contains("full lower-case commit ID")
        );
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
        let fixture = released(&mut environment);
        let output_directory = fixture.project.root().join("github-output-directory");
        fs::create_dir(&output_directory).unwrap();
        environment.set("GITHUB_OUTPUT", output_directory.as_os_str());
        let (api, server) =
            crate::crates_io::tests::mock_server(vec![versions(&[]), versions(&[])]);
        set_crates_io_api(&mut environment, &api);

        assert!(check(&fixture.project, "1.2.3", &fixture.sha, "main").is_err());
        server.join().unwrap();
    }

    #[test]
    fn detects_a_version_raise_against_the_first_parent_and_appends_github_outputs() {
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

        let result = detect(&project, "", &sha).unwrap();

        assert_eq!(result, json!({"release": true, "version": "1.2.3"}));
        assert_eq!(
            fs::read_to_string(output).unwrap(),
            "release=true\nversion=1.2.3\n"
        );
        // An explicit base is compared in the same way, and a tag may already name the commit.
        git_ok(&project, &["tag", "v1.2.3", &sha]);
        assert_eq!(detect(&project, &base, "HEAD").unwrap()["release"], true);
        // Compared with itself, the version is unchanged.
        assert_eq!(detect(&project, &sha, &sha).unwrap()["release"], false);
    }

    #[test]
    fn detects_a_first_release_from_a_parent_without_the_packages_or_from_a_root_commit() {
        let mut environment = Environment::new();
        let project = Project::new();
        project.write("README.md", "Initial project overview.\n");
        project.write("releases.md", "# Releases\n");
        prepare_workspace(&project, &mut environment);
        initialize_git(&project, false);
        environment.remove("GITHUB_OUTPUT");

        project.single_package("fixture", "0.1.0");
        prepare_notes(&project, "v0.1.0");
        let sha = commit(&project);
        assert_eq!(
            detect(&project, "", &sha).unwrap(),
            json!({"release": true, "version": "0.1.0"})
        );

        let root = unreleased_project("0.0.1");
        prepare_workspace(&root, &mut environment);
        root.write(".gitignore", "/bin/\n/cargo-arguments.log\n");
        git_ok(&root, &["init", "--quiet"]);
        git_ok(&root, &["config", "user.name", "Test User"]);
        git_ok(&root, &["config", "user.email", "test@example.com"]);
        git_ok(&root, &["add", "-A"]);
        git_ok(&root, &["commit", "--quiet", "-m", "Start the project."]);
        // The root commit raises the version from 0.0.0, so it needs release notes.
        assert!(
            detect(&root, "", "HEAD")
                .unwrap_err()
                .to_string()
                .contains("rises to 0.0.1, so releases.md must contain a '## v0.0.1' heading")
        );
    }

    #[test]
    fn never_releases_version_zero() {
        let mut environment = Environment::new();
        let project = unreleased_project("0.0.0");
        prepare_workspace(&project, &mut environment);
        initialize_git(&project, false);
        environment.remove("GITHUB_OUTPUT");
        project.write("src/lib.rs", "// a new code base\n");
        let sha = commit_message(&project, "Write the library.");
        assert_eq!(
            detect(&project, "", &sha).unwrap(),
            json!({"release": false, "version": ""})
        );
        // A root commit at 0.0.0 is not a release either.
        let root = git_ok(&project, &["rev-list", "--max-parents=0", "HEAD"]);
        git_ok(&project, &["checkout", "--quiet", "--detach", &root]);
        assert_eq!(detect(&project, "", &root).unwrap()["release"], false);

        for task in [
            check(&project, "0.0.0", &sha, "main").map(|_| ()),
            publish(&project, "0.0.0", &sha, false).map(|_| ()),
        ] {
            assert!(task.unwrap_err().to_string().contains("version 0.0.0"));
        }
    }

    #[test]
    fn a_commit_that_keeps_the_version_is_not_a_release_whatever_its_message_says() {
        let mut environment = Environment::new();
        environment.remove("GITHUB_OUTPUT");
        let project = release_project("1.2.3");
        prepare_workspace(&project, &mut environment);
        initialize_git(&project, false);
        for message in [
            "Bump patch version.",
            "Release: v1.2.3",
            "Bump patch version.\n\nRelease: v1.2.3",
        ] {
            let sha = commit_message(&project, message);
            assert_eq!(
                detect(&project, "", &sha).unwrap(),
                json!({"release": false, "version": ""})
            );
        }
    }

    #[test]
    fn rejects_invalid_revisions_lower_versions_missing_notes_and_conflicting_tags() {
        let mut environment = Environment::new();
        environment.remove("GITHUB_OUTPUT");
        let project = release_project("1.2.3");
        prepare_workspace(&project, &mut environment);
        let base = initialize_git(&project, false);

        for (base, sha) in [("", ""), ("", "bad\nsha"), ("", "--all"), ("-x", "HEAD")] {
            assert!(
                detect(&project, base, sha)
                    .unwrap_err()
                    .to_string()
                    .contains("must be a nonempty Git revision"),
                "{base:?} {sha:?}"
            );
        }
        assert!(
            detect(&project, "missing-revision", "HEAD")
                .unwrap_err()
                .to_string()
                .contains("missing-revision is not a commit")
        );

        project.write(
            "Cargo.toml",
            "[package]\nname = \"fixture\"\nversion = \"1.2.2\"\nedition = \"2024\"\n",
        );
        let sha = commit(&project);
        assert!(
            detect(&project, "", &sha)
                .unwrap_err()
                .to_string()
                .contains("1.2.2 is lower than previous version 1.2.3")
        );

        project.write(
            "Cargo.toml",
            "[package]\nname = \"fixture\"\nversion = \"1.2.4\"\nedition = \"2024\"\n",
        );
        fs::remove_file(project.root().join("releases.md")).unwrap();
        let sha = commit(&project);
        assert!(
            detect(&project, &base, &sha)
                .unwrap_err()
                .to_string()
                .contains("could not read releases.md")
        );
        project.write("releases.md", "# Releases\n\n## v1.2.3\n\nOld notes.\n");
        assert!(
            detect(&project, &base, &sha)
                .unwrap_err()
                .to_string()
                .contains("must contain a '## v1.2.4' heading")
        );

        project.write("releases.md", "# Releases\n\n## v1.2.4\n\nNew notes.\n");
        assert!(
            detect(&project, &base, "missing-revision")
                .unwrap_err()
                .to_string()
                .contains("missing-revision is not a commit")
        );
        git_ok(&project, &["tag", "v1.2.4", &base]);
        assert!(
            detect(&project, &base, &sha)
                .unwrap_err()
                .to_string()
                .contains("already exists at a different commit")
        );
    }

    #[test]
    fn reports_detect_release_metadata_previous_version_and_git_errors() {
        let mut environment = Environment::new();
        let metadata_failure = release_project("1.2.3");
        initialize_git(&metadata_failure, false);
        environment.set(
            "CARGO",
            metadata_failure.root().join("missing-cargo").as_os_str(),
        );
        assert!(detect(&metadata_failure, "", "HEAD").is_err());

        let invalid_previous = release_project("not-a-version");
        initialize_git(&invalid_previous, false);
        invalid_previous.write(
            "Cargo.toml",
            "[package]\nname = \"fixture\"\nversion = \"1.2.3\"\nedition = \"2024\"\n",
        );
        invalid_previous.cargo_proxy(&mut environment, None);
        let sha = commit(&invalid_previous);
        assert!(
            detect(&invalid_previous, "", &sha)
                .unwrap_err()
                .to_string()
                .contains("stable MAJOR.MINOR.PATCH")
        );

        let unparsable = release_project("1.2.3");
        prepare_workspace(&unparsable, &mut environment);
        unparsable.write("Cargo.toml", "not valid toml");
        initialize_git(&unparsable, false);
        unparsable.single_package("fixture", "1.2.4");
        let sha = commit(&unparsable);
        assert!(
            detect(&unparsable, "", &sha)
                .unwrap_err()
                .to_string()
                .contains("could not parse previous workspace")
        );

        let failing_git = release_project("1.2.3");
        prepare_workspace(&failing_git, &mut environment);
        initialize_git(&failing_git, false);
        failing_git.git_proxy(&mut environment, Some("rev-parse"));
        assert!(
            detect(&failing_git, "", "HEAD")
                .unwrap_err()
                .to_string()
                .contains("could not check whether the clone is shallow: fake git failure")
        );
        let path = environment.original("PATH").unwrap_or_default();
        environment.set("PATH", &path);
        failing_git.git_failing(
            &mut environment,
            "rev-parse --verify --quiet HEAD^1^{commit}",
        );
        assert!(
            detect(&failing_git, "", "HEAD")
                .unwrap_err()
                .to_string()
                .contains("could not resolve HEAD^1^{commit}: fake git failure")
        );

        let missing_git = release_project("1.2.3");
        missing_git.cargo_proxy(&mut environment, None);
        environment.set("PATH", missing_git.root().as_os_str());
        assert!(
            detect(&missing_git, "", "HEAD")
                .unwrap_err()
                .to_string()
                .contains("could not run git")
        );
    }

    #[test]
    fn detects_a_first_release_after_renaming_a_package_and_resetting_its_version() {
        let mut environment = Environment::new();
        environment.remove("GITHUB_OUTPUT");
        let project = release_project("1.2.3");
        prepare_workspace(&project, &mut environment);
        initialize_git(&project, false);
        project.single_package("renamed-fixture", "0.1.0");
        prepare_notes(&project, "v0.1.0");
        let sha = commit_message(&project, "Bump minor version.");
        assert_eq!(
            detect(&project, "", &sha).unwrap(),
            json!({"release": true, "version": "0.1.0"})
        );
    }

    #[test]
    fn invalid_prefix_prevents_release_preparation_detection_and_publication() {
        let mut environment = Environment::new();
        environment.remove("GITHUB_OUTPUT");
        let fixture = released(&mut environment);
        let project = &fixture.project;
        let manifest = fs::read_to_string(project.root().join("Cargo.toml")).unwrap();
        project.write(
            "Cargo.toml",
            &format!("{manifest}\n[workspace.metadata.bake.release]\ntag-prefix = 42\n"),
        );
        unreachable_crates_io(&mut environment);
        let expected = "tag-prefix must be a string";
        assert!(
            crate::release::prepare(&context(project), "1.2.3")
                .unwrap_err()
                .to_string()
                .contains(expected)
        );
        assert!(
            detect(project, "", &fixture.sha)
                .unwrap_err()
                .to_string()
                .contains(expected)
        );
        assert!(
            publish(project, "1.2.3", &fixture.sha, false)
                .unwrap_err()
                .to_string()
                .contains(expected)
        );
        assert!(!project.cargo_arguments().contains("package --locked"));
        assert!(!project.cargo_arguments().contains("publish --"));
    }

    #[test]
    fn validates_a_pull_request_merge_candidate_against_its_target_branch() {
        let mut environment = Environment::new();
        environment.remove("GITHUB_OUTPUT");
        let project = unreleased_project("1.2.2");
        prepare_workspace(&project, &mut environment);
        let base = initialize_git(&project, false);
        git_ok(&project, &["checkout", "--quiet", "-b", "release"]);
        project.single_package("fixture", "1.2.3");
        prepare_notes(&project, "v1.2.3");
        let head = commit(&project);
        // GitHub checks out a merge of the pull request into its target branch, whose first parent is the target.
        let merge = |change: Option<(&str, &str)>| {
            git_ok(&project, &["checkout", "--quiet", "--detach", &base]);
            if let Some((path, subject)) = change {
                project.write(path, "A concurrent main branch change.\n");
                git_ok(&project, &["add", path]);
                git_ok(&project, &["commit", "--quiet", "-m", subject]);
            }
            git_ok(
                &project,
                &[
                    "merge",
                    "--quiet",
                    "--no-ff",
                    "release",
                    "-m",
                    "Merge release branch.",
                ],
            );
        };

        merge(None);
        assert_eq!(
            detect(&project, "", &head).unwrap(),
            json!({"release": true, "version": "1.2.3"})
        );

        // Maintenance-only changes appear in no notes, so they do not make the release stale.
        merge(Some((".github/workflows/test.yml", "Update CI.")));
        assert_eq!(detect(&project, "", &head).unwrap()["release"], true);

        // A change merged after the release was prepared is missing from its notes.
        merge(Some(("unrelated.txt", "Update main.")));
        let error = detect(&project, "", &head).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("differs from the notes generated"),
            "{error}"
        );
    }

    #[test]
    fn a_change_queued_behind_a_release_is_not_itself_a_release() {
        let mut environment = Environment::new();
        environment.remove("GITHUB_OUTPUT");
        let project = unreleased_project("1.2.2");
        prepare_workspace(&project, &mut environment);
        initialize_git(&project, false);
        project.single_package("fixture", "1.2.3");
        prepare_notes(&project, "v1.2.3");
        let release = commit(&project);
        // The merge queue checks each pull request on top of those ahead of it.
        project.write("src/lib.rs", "// queued change\n");
        let queued = commit_message(&project, "Change the library.");

        assert_eq!(
            detect(&project, "", &queued).unwrap(),
            json!({"release": false, "version": ""})
        );
        git_ok(&project, &["checkout", "--quiet", "--detach", &release]);
        assert_eq!(detect(&project, "", &release).unwrap()["release"], true);
    }

    #[test]
    fn rejects_release_notes_edited_by_hand() {
        let mut environment = Environment::new();
        environment.remove("GITHUB_OUTPUT");
        let project = unreleased_project("1.2.2");
        prepare_workspace(&project, &mut environment);
        initialize_git(&project, false);
        project.single_package("fixture", "1.2.3");
        prepare_notes(&project, "v1.2.3");
        let notes = fs::read_to_string(project.root().join("releases.md")).unwrap();
        project.write(
            "releases.md",
            &notes.replace("- fixture", "- A hand-written line."),
        );
        let sha = commit(&project);

        let error = detect(&project, "", &sha).unwrap_err();
        assert!(
            error.to_string().contains("A hand-written line."),
            "{error}"
        );
    }

    #[test]
    fn checks_that_a_merged_release_can_be_published_and_tagged() {
        let mut environment = Environment::new();
        let fixture = released(&mut environment);
        let output = set_release_output(&mut environment, &fixture.project);
        let (api, server) =
            crate::crates_io::tests::mock_server(vec![versions(&["1.2.3"]), versions(&["1.2.2"])]);
        set_crates_io_api(&mut environment, &api);

        let result = check(&fixture.project, "1.2.3", &fixture.sha, "main").unwrap();

        assert_eq!(
            result,
            json!({"tag": "v1.2.3", "tagged": false, "has_packages": true, "packages": ["beta"]})
        );
        assert_eq!(fs::read_to_string(output).unwrap(), "has_packages=true\n");
        assert_eq!(server.join().unwrap().len(), 2);
    }

    #[test]
    fn refuses_a_release_that_cannot_be_published_before_asking_crates_io() {
        let mut environment = Environment::new();
        let fixture = released(&mut environment);
        let project = &fixture.project;
        let sha = fixture.sha.as_str();
        unreachable_crates_io(&mut environment);
        let error = |version: &str, sha: &str, branch: &str| {
            check(project, version, sha, branch)
                .unwrap_err()
                .to_string()
        };

        assert!(error("1.2.3", "abc123", "main").contains("full lower-case commit ID"));
        assert!(error("1.2.3", sha, "feature/x").contains("branch must contain"));
        assert!(error("1.2", sha, "main").contains("stable MAJOR.MINOR.PATCH"));
        assert!(error("0.0.0", sha, "main").contains("never released"));
        assert!(error("1.2.3", &fixture.parent, "main").contains(&format!(
            "the checked-out commit is {sha}, not the release commit"
        )));
        assert!(
            error("1.2.4", sha, "main")
                .contains("does not raise the workspace version to 1.2.4, so it is not the release commit for v1.2.4")
        );
        assert!(error("1.2.3", sha, "missing").contains("git fetch origin missing failed"));

        git_ok(project, &["tag", "v1.2.3", &fixture.parent]);
        assert!(error("1.2.3", sha, "main").contains("already exists at a different commit"));
        git_ok(project, &["tag", "--delete", "v1.2.3"]);

        // A release commit that was never merged to main.
        workspace_at(project, "1.2.4");
        let unmerged = commit(project);
        assert!(
            error("1.2.4", &unmerged, "main")
                .contains("is not on the first-parent history of main")
        );

        // A merged commit that does not change the version.
        git_ok(project, &["checkout", "--quiet", "--detach", sha]);
        project.write("alpha/src/lib.rs", "// changed\n");
        let later = commit_message(project, "Change alpha.");
        push_main(project);
        assert!(error("1.2.3", &later, "main").contains("does not raise the workspace version"));

        project.git_proxy(&mut environment, Some("rev-list"));
        assert!(error("1.2.3", &later, "main").contains("could not read the history"));
        environment.set("BAKE_TEST_GIT_FAILURE", "");

        git_ok(
            project,
            &["remote", "set-url", "origin", "/nonexistent/origin.git"],
        );
        let failure = error("1.2.3", &later, "main");
        assert!(
            failure.contains("git fetch origin main failed"),
            "{failure}"
        );
    }

    #[test]
    fn refuses_to_publish_a_commit_whose_workflows_differ_from_the_branch_unless_it_is_tagged() {
        let mut environment = Environment::new();
        let fixture = released(&mut environment);
        let project = &fixture.project;
        project.write(".github/workflows/test.yml", "# CI\n");
        commit_message(project, "Update CI.");
        push_main(project);
        git_ok(project, &["checkout", "--quiet", "--detach", &fixture.sha]);
        unreachable_crates_io(&mut environment);

        let error = check(project, "1.2.3", &fixture.sha, "main")
            .unwrap_err()
            .to_string();
        assert!(error.contains("differ from those of main's tip"), "{error}");
        assert!(error.contains("stopped before publishing"), "{error}");
        assert!(error.contains(&format!(
            "`git tag -a v1.2.3 {} -m \"Release v1.2.3\" && git push origin v1.2.3`",
            fixture.sha
        )));

        // Once tagged by hand, the release goes ahead and keeps the tag.
        git_ok(
            project,
            &["tag", "-a", "v1.2.3", &fixture.sha, "-m", "Release v1.2.3"],
        );
        let (api, server) =
            crate::crates_io::tests::mock_server(vec![versions(&["1.2.3"]), versions(&["1.2.3"])]);
        set_crates_io_api(&mut environment, &api);
        assert_eq!(
            check(project, "1.2.3", &fixture.sha, "main").unwrap()["tagged"],
            true
        );
        server.join().unwrap();
    }

    #[test]
    fn refuses_to_publish_anything_when_a_package_is_not_on_crates_io() {
        let mut environment = Environment::new();
        let fixture = released(&mut environment);
        let project = &fixture.project;
        let (api, server) = crate::crates_io::tests::mock_server(vec![
            (404, "crate not found"),
            versions(&["1.2.2"]),
            (404, "crate not found"),
            (404, "crate not found"),
            (404, "crate not found"),
            versions(&["1.2.2"]),
        ]);
        set_crates_io_api(&mut environment, &api);

        let error = check(project, "1.2.3", &fixture.sha, "main")
            .unwrap_err()
            .to_string();
        assert!(error.contains("alpha is not on crates.io yet"), "{error}");
        assert!(error.contains(&format!(
            "From a checkout of {0} (`git fetch origin && git switch --detach {0}`), run `cargo bake cargo:bootstrap`",
            fixture.sha
        )));
        assert!(
            publish(project, "1.2.3", &fixture.sha, true)
                .unwrap_err()
                .to_string()
                .contains("alpha, beta are not on crates.io yet")
        );
        assert!(
            publish(project, "1.2.3", &fixture.sha, false)
                .unwrap_err()
                .to_string()
                .contains("alpha is not on crates.io yet")
        );
        server.join().unwrap();
        assert!(!project.cargo_arguments().contains("publish --"));
        assert!(
            !git(project, &["rev-parse", "refs/tags/v1.2.3"])
                .status
                .success()
        );
    }

    #[test]
    fn a_dry_publish_reports_the_plan_without_acting() {
        let mut environment = Environment::new();
        let fixture = released(&mut environment);
        let project = &fixture.project;
        let (api, server) =
            crate::crates_io::tests::mock_server(vec![versions(&["1.2.3"]), versions(&[])]);
        set_crates_io_api(&mut environment, &api);

        let result = publish(project, "1.2.3", &fixture.sha, true).unwrap();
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
        assert!(!project.cargo_arguments().contains("publish --"));
        assert!(
            !git(project, &["rev-parse", "refs/tags/v1.2.3"])
                .status
                .success()
        );
        server.join().unwrap();
    }

    #[test]
    fn publishes_remaining_packages_tags_the_commit_and_creates_a_release() {
        let mut environment = Environment::new();
        let fixture = released(&mut environment);
        let project = &fixture.project;
        install_gh(project, &mut environment);
        let (api, server) =
            crate::crates_io::tests::mock_server(vec![versions(&["1.2.3"]), versions(&["1.2.2"])]);
        set_crates_io_api(&mut environment, &api);

        let result = publish(project, "1.2.3", &fixture.sha, false).unwrap();
        assert_eq!(
            result.to_string(),
            "Released v1.2.3: https://github.com/socketry/fixture/releases/tag/v1.2.3\nPublished to crates.io: beta\nAlready published: alpha"
        );
        let result = serde_json::to_value(&result).unwrap();

        assert_eq!(result["tag"], "v1.2.3");
        assert_eq!(result["published"], json!(["beta"]));
        assert_eq!(result["already_published"], json!(["alpha"]));
        assert!(
            project
                .cargo_arguments()
                .contains("publish --workspace --locked --exclude alpha")
        );
        assert!(
            fs::read_to_string(project.root().join("gh-release-notes"))
                .unwrap()
                .contains("- fixture")
        );
        assert_eq!(server.join().unwrap().len(), 2);
        // The annotated tag was pushed and names the release commit.
        let origin = project.root().join("origin.git");
        let pushed = Command::new("git")
            .arg("--git-dir")
            .arg(&origin)
            .args(["rev-parse", "refs/tags/v1.2.3^{commit}"])
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&pushed.stdout).trim(), fixture.sha);
        assert_eq!(
            git_ok(project, &["cat-file", "-t", "refs/tags/v1.2.3"]),
            "tag"
        );
    }

    #[test]
    fn a_re_run_keeps_the_tag_and_publishes_nothing_already_published() {
        let mut environment = Environment::new();
        let fixture = released(&mut environment);
        let project = &fixture.project;
        install_gh(project, &mut environment);
        git_ok(
            project,
            &["tag", "-a", "v1.2.3", &fixture.sha, "-m", "Release v1.2.3"],
        );
        // A push of the tag would fail, so none may be made.
        git_ok(
            project,
            &[
                "remote",
                "set-url",
                "--push",
                "origin",
                "/nonexistent/origin.git",
            ],
        );
        let output = set_release_output(&mut environment, project);
        let (api, server) = crate::crates_io::tests::mock_server(vec![
            versions(&["1.2.3"]),
            versions(&["1.2.3"]),
            versions(&["1.2.3"]),
            versions(&["1.2.3"]),
        ]);
        set_crates_io_api(&mut environment, &api);

        assert_eq!(
            check(project, "1.2.3", &fixture.sha, "main").unwrap(),
            json!({"tag": "v1.2.3", "tagged": true, "has_packages": false, "packages": []})
        );
        assert_eq!(fs::read_to_string(output).unwrap(), "has_packages=false\n");

        let result = publish(project, "1.2.3", &fixture.sha, false).unwrap();
        assert!(
            result
                .to_string()
                .ends_with("\nPublished to crates.io: none\nAlready published: alpha, beta"),
            "{result}"
        );
        assert!(!project.cargo_arguments().contains("publish --"));
        server.join().unwrap();
    }

    #[test]
    fn reports_publish_tag_and_github_release_failures() {
        let mut environment = Environment::new();
        let fixture = released(&mut environment);
        let project = &fixture.project;
        install_gh(project, &mut environment);
        let (api, server) = crate::crates_io::tests::mock_server(vec![
            versions(&[]),
            versions(&[]),
            versions(&["1.2.3"]),
            versions(&["1.2.3"]),
        ]);
        set_crates_io_api(&mut environment, &api);

        environment.set("BAKE_TEST_CARGO_FAILURE", "publish");
        let error = publish(project, "1.2.3", &fixture.sha, false)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("cargo publish --workspace --locked failed"),
            "{error}"
        );
        assert!(
            !git(project, &["rev-parse", "refs/tags/v1.2.3"])
                .status
                .success()
        );
        environment.set("BAKE_TEST_CARGO_FAILURE", "");

        // The remote refuses the tag.
        project.write("origin.git/hooks/pre-receive", "#!/bin/sh\nexit 1\n");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(
                project.root().join("origin.git/hooks/pre-receive"),
                fs::Permissions::from_mode(0o755),
            )
            .unwrap();
        }
        assert!(
            publish(project, "1.2.3", &fixture.sha, false)
                .unwrap_err()
                .to_string()
                .contains("git push origin refs/tags/v1.2.3 failed")
        );
        server.join().unwrap();

        let fixture = released(&mut environment);
        let project = &fixture.project;
        project.executable(
            "gh",
            "#!/bin/sh\nif [ \"$1 $2\" = 'release view' ]; then echo 'release not found' >&2; exit 1; fi\necho 'release creation denied' >&2; exit 1\n",
        );
        environment.prepend_path(&project.root().join("bin"));
        let (api, server) =
            crate::crates_io::tests::mock_server(vec![versions(&["1.2.3"]), versions(&["1.2.3"])]);
        set_crates_io_api(&mut environment, &api);
        assert!(
            publish(project, "1.2.3", &fixture.sha, false)
                .unwrap_err()
                .to_string()
                .contains("GitHub release creation failed")
        );
        server.join().unwrap();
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
        let sha = commit_message(&project, "Rename the package.");
        push_main(&project);

        assert_eq!(
            crate::release::prepare(&context(&project), "0.1.0").unwrap()["tag"],
            "base-v0.1.0"
        );
        assert_eq!(
            detect_release(&mut context(&project), base.clone(), sha.clone()).unwrap(),
            json!({"release": true, "version": "0.1.0"})
        );

        install_gh(&project, &mut environment);
        let (api, server) = crate::crates_io::tests::mock_server(vec![versions(&[])]);
        set_crates_io_api(&mut environment, &api);
        let result = publish_release(
            &mut context(&project),
            "0.1.0".to_owned(),
            sha.clone(),
            "main".to_owned(),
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

    /// A workspace at `version` with packages `first` and `second`, whose manifests end with the given lines.
    fn two_package_workspace(project: &Project, (version, first, second): (&str, &str, &str)) {
        project.write(
            "Cargo.toml",
            &format!("[workspace]\nmembers = [\"first\", \"second\"]\nresolver = \"3\"\n\n[workspace.package]\nversion = {version:?}\nedition = \"2024\"\n"),
        );
        for (name, lines) in [("first", first), ("second", second)] {
            project.write(
                format!("{name}/Cargo.toml"),
                &format!("[package]\nname = {name:?}\nedition.workspace = true\n{lines}"),
            );
            project.write(format!("{name}/src/lib.rs"), "// fixture\n");
        }
    }

    /// A project whose base commit is `two_package_workspace(base)`, changed to `two_package_workspace(changed)` and committed, with the notes for `release` when it is a release.
    fn changed_workspace(
        environment: &mut Environment,
        base: (&str, &str, &str),
        changed: (&str, &str, &str),
        release: Option<&str>,
    ) -> (Project, String) {
        let project = Project::new();
        project.write("releases.md", "# Releases\n");
        two_package_workspace(&project, base);
        prepare_workspace(&project, environment);
        initialize_git(&project, false);
        environment.remove("GITHUB_OUTPUT");
        two_package_workspace(&project, changed);
        if let Some(tag) = release {
            prepare_notes(&project, tag);
        }
        let sha = commit_message(&project, "Change the publishable packages.");
        (project, sha)
    }

    #[test]
    fn compares_only_the_packages_that_the_base_could_publish() {
        let mut environment = Environment::new();
        let private = "version = \"0.0.0\"\npublish = false\n";
        let inherited = "version.workspace = true\n";
        let inherited_private = "version.workspace = true\npublish = false\n";

        // A package made publishable at the workspace's version is not a release.
        let (project, sha) = changed_workspace(
            &mut environment,
            ("0.8.0", inherited, private),
            ("0.8.0", inherited, inherited),
            None,
        );
        assert_eq!(
            detect(&project, "", &sha).unwrap(),
            json!({"release": false, "version": ""})
        );
        assert_eq!(
            release_commit_version(&context(&project), &sha).unwrap(),
            None
        );

        // One made publishable at another version fails, as before, because the publishable packages must share one version.
        let (project, sha) = changed_workspace(
            &mut environment,
            ("0.8.0", inherited, private),
            ("0.8.0", inherited, "version = \"0.9.0\"\n"),
            None,
        );
        let error = detect(&project, "", &sha).unwrap_err().to_string();
        assert!(
            error.contains("publishable workspace packages must share one version"),
            "{error}"
        );

        // One made publishable while the workspace version rises is released with the others.
        let (project, sha) = changed_workspace(
            &mut environment,
            ("0.8.0", inherited, private),
            ("0.9.0", inherited, inherited),
            Some("v0.9.0"),
        );
        assert_eq!(
            detect(&project, "", &sha).unwrap(),
            json!({"release": true, "version": "0.9.0"})
        );
        assert_eq!(
            release_commit_version(&context(&project), &sha).unwrap(),
            Some(Version::parse("0.9.0").unwrap())
        );

        // A package that stops being publishable leaves the comparison, as before, whatever its version becomes.
        let (project, sha) = changed_workspace(
            &mut environment,
            ("0.8.0", inherited, inherited),
            ("0.8.0", inherited, private),
            None,
        );
        assert_eq!(detect(&project, "", &sha).unwrap()["release"], false);

        // When the packages compared include none that the base could publish, as when those become private, move, or are renamed or removed, all of them are compared, as before. Here the private package shares the base's version, so the version may be neither lowered nor released again; a private package at another version anchors the comparison at that version, as before.
        let swapped = |environment: &mut Environment, version| {
            changed_workspace(
                environment,
                ("0.8.0", inherited, inherited_private),
                (version, inherited_private, inherited),
                None,
            )
        };
        let (project, sha) = swapped(&mut environment, "0.8.0");
        assert_eq!(detect(&project, "", &sha).unwrap()["release"], false);
        let (project, sha) = swapped(&mut environment, "0.5.0");
        let error = detect(&project, "", &sha).unwrap_err().to_string();
        assert!(
            error.contains("workspace version 0.5.0 is lower than previous version 0.8.0"),
            "{error}"
        );
        let project = Project::new();
        project.write("releases.md", "# Releases\n");
        two_package_workspace(&project, ("0.8.0", inherited, inherited_private));
        prepare_workspace(&project, &mut environment);
        initialize_git(&project, false);
        git_ok(&project, &["mv", "first", "moved"]);
        two_package_workspace(&project, ("0.5.0", inherited, inherited));
        fs::remove_dir_all(project.root().join("first")).unwrap();
        project.write(
            "Cargo.toml",
            "[workspace]\nmembers = [\"moved\", \"second\"]\nresolver = \"3\"\n\n[workspace.package]\nversion = \"0.5.0\"\nedition = \"2024\"\n",
        );
        let sha = commit_message(&project, "Move the first package.");
        let error = detect(&project, "", &sha).unwrap_err().to_string();
        assert!(
            error.contains("workspace version 0.5.0 is lower than previous version 0.8.0"),
            "{error}"
        );

        // The packages that the base could publish still have to share one version there.
        let (project, sha) = changed_workspace(
            &mut environment,
            ("0.8.0", inherited, "version = \"0.7.0\"\n"),
            ("0.8.0", inherited, inherited),
            None,
        );
        let error = detect(&project, "", &sha).unwrap_err().to_string();
        assert!(
            error.contains("previous publishable packages did not share one version: 0.7.0, 0.8.0"),
            "{error}"
        );
    }

    #[test]
    fn compares_every_package_when_the_base_could_publish_none() {
        let mut environment = Environment::new();
        let private = "version.workspace = true\npublish = false\n";
        let inherited = "version.workspace = true\n";

        // Making the only publishable package publishable at the base's version is not a release, as for a package joining others.
        let (project, sha) = changed_workspace(
            &mut environment,
            ("0.8.0", private, private),
            ("0.8.0", inherited, private),
            None,
        );
        assert_eq!(
            detect(&project, "", &sha).unwrap(),
            json!({"release": false, "version": ""})
        );

        // The private version still anchors the comparison.
        let (project, sha) = changed_workspace(
            &mut environment,
            ("0.8.0", private, private),
            ("0.5.0", inherited, private),
            None,
        );
        let error = detect(&project, "", &sha).unwrap_err().to_string();
        assert!(
            error.contains("workspace version 0.5.0 is lower than previous version 0.8.0"),
            "{error}"
        );
        let (project, sha) = changed_workspace(
            &mut environment,
            ("0.8.0", private, private),
            ("0.9.0", inherited, private),
            Some("v0.9.0"),
        );
        assert_eq!(
            detect(&project, "", &sha).unwrap(),
            json!({"release": true, "version": "0.9.0"})
        );
    }

    #[test]
    fn reads_publish_as_cargo_metadata_does() {
        let workspace = |source: &str| parse_manifest(source, "workspace manifest").unwrap();
        let publishing = workspace("[workspace.package]\npublish = [\"crates-io\"]\n");
        let private = workspace("[workspace.package]\npublish = false\n");
        let unset = workspace("[workspace.package]\nversion = \"1.0.0\"\n");
        fn package(document: &DocumentMut) -> Option<&dyn TableLike> {
            document["workspace"]["package"].as_table_like()
        }

        for (publish, workspace_package, expected) in [
            ("", None, true),
            ("publish = true\n", None, true),
            ("publish = false\n", package(&publishing), false),
            ("publish = []\n", None, false),
            ("publish = [\"crates-io\"]\n", None, true),
            ("publish = [\"internal\", \"crates-io\"]\n", None, true),
            ("publish = [\"internal\"]\n", None, false),
            ("publish.workspace = true\n", package(&publishing), true),
            ("publish = { workspace = true }\n", package(&private), false),
            // Cargo rejects these, so no base has them; like `workspace_packages`, they are read as publishable.
            ("publish.workspace = true\n", package(&unset), true),
            ("publish.workspace = true\n", None, true),
            ("publish.workspace = false\n", package(&private), true),
            ("publish = \"crates-io\"\n", None, true),
        ] {
            let manifest = parse_manifest(
                &format!("[package]\nname = \"fixture\"\n{publish}"),
                "fixture manifest",
            )
            .unwrap();
            assert_eq!(
                publishable(&manifest, workspace_package),
                expected,
                "{publish}"
            );
        }
        let inline = parse_manifest(
            "package = { name = \"fixture\", publish = false }\n",
            "fixture manifest",
        )
        .unwrap();
        assert!(!publishable(&inline, None));
        assert!(publishable(&DocumentMut::new(), package(&private)));

        // The base's `[workspace.package]` decides an inherited setting.
        let mut environment = Environment::new();
        let project = Project::new();
        project.write(
            "Cargo.toml",
            "[workspace]\nmembers = [\"first\", \"second\"]\nresolver = \"3\"\n\n[workspace.package]\nversion = \"0.8.0\"\nedition = \"2024\"\npublish = false\n",
        );
        project.write(
            "first/Cargo.toml",
            "[package]\nname = \"first\"\nversion.workspace = true\nedition.workspace = true\npublish = true\n",
        );
        project.write("first/src/lib.rs", "// first\n");
        project.write(
            "second/Cargo.toml",
            "[package]\nname = \"second\"\nversion = \"0.0.0\"\nedition.workspace = true\npublish.workspace = true\n",
        );
        project.write("second/src/lib.rs", "// second\n");
        prepare_workspace(&project, &mut environment);
        let base = initialize_git(&project, false);
        project.write(
            "second/Cargo.toml",
            "[package]\nname = \"second\"\nversion.workspace = true\nedition.workspace = true\npublish = true\n",
        );
        assert_eq!(
            previous_versions(&context(&project), &base).unwrap(),
            Some("0.8.0".to_owned())
        );
    }

    /// A root manifest whose `[workspace.package]` holds `fields`, as a table (`layout` 0), as an inline `package` table under `[workspace]` (1), or inside an inline `workspace` table (2).
    fn workspace_manifest(layout: usize, fields: &[&str]) -> String {
        let members = "members = [\"first\", \"second\"]";
        match layout {
            0 => format!(
                "[workspace]\n{members}\nresolver = \"3\"\n\n[workspace.package]\n{}\n",
                fields.join("\n")
            ),
            1 => format!(
                "[workspace]\n{members}\nresolver = \"3\"\npackage = {{ {} }}\n",
                fields.join(", ")
            ),
            _ => format!(
                "workspace = {{ {members}, resolver = \"3\", package = {{ {} }} }}\n",
                fields.join(", ")
            ),
        }
    }

    #[test]
    fn reads_the_base_workspace_package_in_every_layout_that_cargo_accepts() {
        let mut environment = Environment::new();
        let inherited = "version.workspace = true\n";
        let version = "version = \"0.8.0\"";
        let edition = "edition = \"2024\"";

        for layout in 0..3 {
            // A project whose base's root manifest is in `layout`, and a commit that makes it `two_package_workspace(changed)`, keeping the root manifest's layout, with the notes for `release`; without `changed`, the commit changes nothing.
            let change = |environment: &mut Environment,
                          fields: &[&str],
                          base: (&str, &str),
                          changed: Option<(&str, &str, &str)>,
                          release: Option<&str>| {
                let project = Project::new();
                project.write("releases.md", "# Releases\n");
                two_package_workspace(&project, ("0.8.0", base.0, base.1));
                project.write("Cargo.toml", &workspace_manifest(layout, fields));
                prepare_workspace(&project, environment);
                initialize_git(&project, false);
                environment.remove("GITHUB_OUTPUT");
                if let Some(changed) = changed {
                    two_package_workspace(&project, changed);
                    let version = format!("version = {:?}", changed.0);
                    project.write(
                        "Cargo.toml",
                        &workspace_manifest(layout, &[&version, edition]),
                    );
                }
                if let Some(tag) = release {
                    prepare_notes(&project, tag);
                }
                let sha = commit_message(&project, "Change the workspace.");
                (project, sha)
            };

            // Every package inherits the base's version, which is unchanged, so it is not released again.
            let (project, sha) = change(
                &mut environment,
                &[version, edition],
                (inherited, inherited),
                Some(("0.8.0", inherited, inherited)),
                None,
            );
            assert_eq!(
                detect(&project, "", &sha).unwrap(),
                json!({"release": false, "version": ""}),
                "layout {layout}"
            );

            // When it rises, the release commit raises the version that the packages inherited, so it can be published.
            let (project, sha) = change(
                &mut environment,
                &[version, edition],
                (inherited, inherited),
                Some(("0.9.0", inherited, inherited)),
                Some("v0.9.0"),
            );
            assert_eq!(
                detect(&project, "", &sha).unwrap(),
                json!({"release": true, "version": "0.9.0"}),
                "layout {layout}"
            );
            assert_eq!(
                release_commit_version(&context(&project), &sha).unwrap(),
                Some(Version::parse("0.9.0").unwrap()),
                "layout {layout}"
            );

            // An explicit version beside an inherited one is compared with it.
            let (project, sha) = change(
                &mut environment,
                &[version, edition],
                (inherited, "version = \"0.7.0\"\n"),
                Some(("0.8.0", inherited, inherited)),
                None,
            );
            let error = detect(&project, "", &sha).unwrap_err().to_string();
            assert!(
                error.contains(
                    "previous publishable packages did not share one version: 0.7.0, 0.8.0"
                ),
                "layout {layout}: {error}"
            );

            // A package that inherits `publish = false` is left out of the comparison, so the inherited version of the other one is not released again.
            let (project, sha) = change(
                &mut environment,
                &[version, edition, "publish = false"],
                ("version = \"0.5.0\"\npublish.workspace = true\n", inherited),
                None,
                None,
            );
            assert_eq!(
                detect(&project, "", &sha).unwrap(),
                json!({"release": false, "version": ""}),
                "layout {layout}"
            );
        }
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
    fn reports_git_failures_at_each_step_of_the_release_checks() {
        let mut environment = Environment::new();
        let fixture = released(&mut environment);
        let project = &fixture.project;
        let sha = fixture.sha.as_str();
        unreachable_crates_io(&mut environment);
        let path = environment.original("PATH").unwrap_or_default();

        for arguments in [
            "rev-parse --verify --quiet refs/tags/v1.2.3^{commit}".to_owned(),
            format!("rev-parse --verify --quiet {sha}^1^{{commit}}"),
            format!("rev-parse --verify --quiet {sha}:.github/workflows"),
            "rev-parse --verify --quiet refs/remotes/origin/main:.github/workflows".to_owned(),
        ] {
            project.git_failing(&mut environment, &arguments);
            let error = check(project, "1.2.3", sha, "main")
                .unwrap_err()
                .to_string();
            assert!(error.contains("fake git failure"), "{arguments}: {error}");
            environment.set("PATH", &path);
        }
        project.git_failing(
            &mut environment,
            "rev-parse --verify --quiet refs/tags/v1.2.3^{commit}",
        );
        assert!(
            detect(project, "", sha)
                .unwrap_err()
                .to_string()
                .contains("fake git failure")
        );
        environment.set("PATH", &path);

        // Git that disappears after fetching the branch cannot read its history.
        let real_git = std::env::split_paths(&path)
            .map(|directory| directory.join("git"))
            .find(|candidate| candidate.is_file())
            .unwrap();
        project.executable(
            "git",
            &format!(
                "#!/bin/sh\n{} \"$@\"; status=$?\nif [ \"$1\" = fetch ]; then /bin/rm -f \"$0\"; fi\nexit $status\n",
                shell_quote(&real_git)
            ),
        );
        environment.set("PATH", project.root().join("bin").as_os_str());
        assert!(
            check(project, "1.2.3", sha, "main")
                .unwrap_err()
                .to_string()
                .contains("could not run git")
        );
        // Without git, the checked-out commit cannot be read.
        assert!(
            check(project, "1.2.3", sha, "main")
                .unwrap_err()
                .to_string()
                .contains("could not run git")
        );
        environment.set("PATH", &path);

        // A version that is not a stable release cannot be compared.
        workspace_at(project, "1.2.4-beta.1");
        let beta = commit_message(project, "Try a prerelease.");
        push_main(project);
        assert!(
            check(project, "1.2.4", &beta, "main")
                .unwrap_err()
                .to_string()
                .contains("stable MAJOR.MINOR.PATCH")
        );
    }

    #[test]
    fn reports_crates_io_and_metadata_failures_during_the_release_checks() {
        let mut environment = Environment::new();
        let fixture = released(&mut environment);
        let project = &fixture.project;
        let (api, server) = crate::crates_io::tests::mock_server(vec![(403, "registry denied")]);
        set_crates_io_api(&mut environment, &api);
        assert!(
            check(project, "1.2.3", &fixture.sha, "main")
                .unwrap_err()
                .to_string()
                .contains("registry denied")
        );
        server.join().unwrap();

        environment.set("CARGO", project.root().join("missing-cargo").as_os_str());
        assert!(bootstrap(project, "publish.yml").is_err());
    }

    fn bootstrap(project: &Project, workflow: &str) -> Result<Value> {
        bootstrap_release(&context(project), "main", workflow, "crates-io")
    }

    #[test]
    fn bootstraps_a_release_with_a_new_package_and_registers_its_publisher() {
        let mut environment = Environment::new();
        let fixture = released(&mut environment);
        let project = &fixture.project;
        github_origin(project, &mut environment);
        environment.set("CARGO_REGISTRY_TOKEN", "test-token");
        let (api, server) = crate::crates_io::tests::mock_server(vec![
            (404, "crate not found"),
            versions(&["1.2.2"]),
            (200, r#"{"github_configs":[]}"#),
            (
                201,
                r#"{"github_config":{"id":3,"crate":"alpha","repository_owner":"socketry","repository_name":"fixture","workflow_filename":"publish.yml","environment":"crates-io"}}"#,
            ),
        ]);
        set_crates_io_api(&mut environment, &api);

        let result = bootstrap(project, "publish.yml").unwrap();

        assert_eq!(result["tag"], "v1.2.3");
        assert_eq!(result["published"], json!(["alpha", "beta"]));
        assert_eq!(result["trusted_publishers"][0]["status"], "created");
        // beta, already on crates.io, keeps its own trusted publishers.
        assert_eq!(result["trusted_publishers"].as_array().unwrap().len(), 1);
        let next = result["next"].as_str().unwrap();
        assert!(
            next.contains(&format!(
                "`gh workflow run publish.yml --ref main -f sha={}`",
                fixture.sha
            )),
            "{next}"
        );
        assert!(next.ends_with("--required true for alpha."), "{next}");
        assert!(
            project
                .cargo_arguments()
                .contains("publish --workspace --locked\n")
        );
        let requests = server.join().unwrap();
        assert!(requests[3].contains("\"crate\":\"alpha\""));
        // Tagging is left to the publish run.
        assert!(
            !git(project, &["rev-parse", "refs/tags/v1.2.3"])
                .status
                .success()
        );
    }

    #[test]
    fn refuses_unneeded_or_unsafe_bootstraps_and_reports_partial_publication() {
        let mut environment = Environment::new();
        let fixture = released(&mut environment);
        let project = &fixture.project;
        environment.set("CARGO_REGISTRY_TOKEN", "test-token");
        let new_package = || vec![(404, "crate not found"), versions(&["1.2.2"])];

        // With every crate on crates.io, the publish run can release it, and a crate
        // that lacks a trusted publisher is registered on its own.
        let (api, server) =
            crate::crates_io::tests::mock_server(vec![versions(&[]), versions(&["1.2.2"])]);
        set_crates_io_api(&mut environment, &api);
        let error = bootstrap(project, "publish.yml").unwrap_err().to_string();
        assert!(
            error.contains("every package of v1.2.3 is already on crates.io"),
            "{error}"
        );
        assert!(error.contains(&format!(
            "`gh workflow run publish.yml --ref main -f sha={}`",
            fixture.sha
        )));
        assert!(error.contains("cargo bake cargo:trusted-publishing:configure PACKAGE"));
        server.join().unwrap();

        // The origin is not a GitHub repository.
        let (api, server) = crate::crates_io::tests::mock_server(new_package());
        set_crates_io_api(&mut environment, &api);
        assert!(
            bootstrap(project, "publish.yml")
                .unwrap_err()
                .to_string()
                .contains("is not a github.com repository")
        );
        server.join().unwrap();

        github_origin(project, &mut environment);
        let (api, server) = crate::crates_io::tests::mock_server(new_package());
        set_crates_io_api(&mut environment, &api);
        assert!(
            bootstrap(project, "../publish.yml")
                .unwrap_err()
                .to_string()
                .contains("workflow must be a filename")
        );
        server.join().unwrap();

        environment.remove("CARGO_REGISTRY_TOKEN");
        let (api, server) = crate::crates_io::tests::mock_server(new_package());
        set_crates_io_api(&mut environment, &api);
        assert!(
            bootstrap(project, "publish.yml")
                .unwrap_err()
                .to_string()
                .contains("set CARGO_REGISTRY_TOKEN")
        );
        server.join().unwrap();
        environment.set("CARGO_REGISTRY_TOKEN", "test-token");

        environment.set("BAKE_TEST_CARGO_FAILURE", "publish");
        let (api, server) = crate::crates_io::tests::mock_server(new_package());
        set_crates_io_api(&mut environment, &api);
        let error = bootstrap(project, "publish.yml").unwrap_err().to_string();
        assert!(error.contains("crates.io publication failed"), "{error}");
        assert!(error.contains("packages uploaded before the failure stay published"));
        assert!(error.contains(
            "register each new package that was uploaded, of alpha, with `cargo bake cargo:trusted-publishing:configure PACKAGE`"
        ));
        server.join().unwrap();
        environment.set("BAKE_TEST_CARGO_FAILURE", "");

        let mut responses = new_package();
        responses.push((403, "registry denied setup"));
        let (api, server) = crate::crates_io::tests::mock_server(responses);
        set_crates_io_api(&mut environment, &api);
        let error = bootstrap(project, "publish.yml").unwrap_err().to_string();
        assert!(
            error.contains("alpha was published, but trusted publisher setup failed"),
            "{error}"
        );
        assert!(error.contains("registry denied setup"));
        assert!(error.contains("run `cargo bake cargo:trusted-publishing:configure alpha`"));
        server.join().unwrap();

        // From a merged commit that is not a release commit.
        project.write("alpha/src/lib.rs", "// changed\n");
        commit_message(project, "Change alpha.");
        push_main(project);
        unreachable_crates_io(&mut environment);
        assert!(
            bootstrap(project, "publish.yml")
                .unwrap_err()
                .to_string()
                .contains("does not raise the workspace version")
        );
    }

    #[test]
    fn refuses_a_shallow_clone_whose_parent_may_be_missing() {
        let mut environment = Environment::new();
        let fixture = released(&mut environment);
        let project = &fixture.project;
        unreachable_crates_io(&mut environment);
        fs::write(
            project.root().join(".git/shallow"),
            format!("{}\n", fixture.sha),
        )
        .unwrap();

        for result in [
            detect(project, "", &fixture.sha).map(|_| ()),
            check(project, "1.2.3", &fixture.sha, "main").map(|_| ()),
        ] {
            let error = result.unwrap_err().to_string();
            assert!(error.contains("the clone is shallow"), "{error}");
        }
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
    fn propagates_errors_while_configuring_or_creating_the_tag() {
        let mut environment = Environment::new();
        let project = Project::new();
        project.executable(
            "git",
            "#!/bin/sh\nif [ \"$*\" = \"$BAKE_TEST_GIT_FAILURE\" ]; then echo rejected >&2; exit 7; fi\nexit 0\n",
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

        environment.set("PATH", project.root().as_os_str());
        assert!(create_release_tag(&context, "v1.2.3", "deadbeef").is_err());
        assert!(run_git(&context, &["status".to_owned()]).is_err());
    }
}

#[cfg(test)]
mod push_tests {
    use super::authenticated_arguments;
    use std::io::Write;
    use std::process::{Command, Stdio};

    fn arguments(variables: &[(&str, &str)]) -> Vec<String> {
        authenticated_arguments(
            ["push", "origin", "refs/tags/v1.2.3"]
                .map(str::to_owned)
                .to_vec(),
            |name| {
                variables
                    .iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| (*value).into())
            },
        )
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
