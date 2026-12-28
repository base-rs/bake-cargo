// Released under the MIT License.
// Copyright, 2026, by Samuel Williams.

use bake::{Context, Error, Result, Value};
use serde_json::json;
use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use tempfile::NamedTempFile;
use toml_edit::{DocumentMut, Item, TableLike, Value as TomlValue};

use crate::cargo_support::{WorkspacePackage, workspace_packages};

#[derive(Clone, Copy)]
pub(crate) enum Component {
    Major,
    Minor,
    Patch,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) struct Version {
    major: u64,
    minor: u64,
    patch: u64,
}

impl Version {
    /// The version a new code base starts at, which is never released.
    pub(crate) const ZERO: Self = Self {
        major: 0,
        minor: 0,
        patch: 0,
    };

    pub(crate) fn parse(value: &str) -> Result<Self> {
        let components: Vec<_> = value.split('.').collect();
        if components.len() != 3 {
            return Err(Error::new(format!(
                "version {value:?} must use the stable MAJOR.MINOR.PATCH form"
            )));
        }

        let mut numbers = [0; 3];
        for (index, component) in components.into_iter().enumerate() {
            if component.is_empty()
                || component.len() > 1 && component.starts_with('0')
                || !component.bytes().all(|byte| byte.is_ascii_digit())
            {
                return Err(Error::new(format!(
                    "version {value:?} must use the stable MAJOR.MINOR.PATCH form"
                )));
            }
            numbers[index] = component
                .parse()
                .map_err(|_| Error::new(format!("version component in {value:?} is too large")))?;
        }

        Ok(Self {
            major: numbers[0],
            minor: numbers[1],
            patch: numbers[2],
        })
    }

    fn increment(self, component: Component) -> Result<Self> {
        match component {
            Component::Major => Ok(Self {
                major: self.major.checked_add(1).ok_or_else(version_overflow)?,
                minor: 0,
                patch: 0,
            }),
            Component::Minor => Ok(Self {
                major: self.major,
                minor: self.minor.checked_add(1).ok_or_else(version_overflow)?,
                patch: 0,
            }),
            Component::Patch => Ok(Self {
                major: self.major,
                minor: self.minor,
                patch: self.patch.checked_add(1).ok_or_else(version_overflow)?,
            }),
        }
    }
}

impl std::fmt::Display for Version {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

fn version_overflow() -> Error {
    Error::new("version component is too large to increment")
}

pub(crate) fn workspace_version(context: &Context) -> Result<Version> {
    let packages = workspace_packages(context)?;
    shared_version(&packages)
}

pub(crate) fn increment(context: &Context, component: Component) -> Result<Value> {
    let packages = workspace_packages(context)?;
    let current = shared_version(&packages)?;
    let next = current.increment(component)?;
    set_workspace_version(context, &packages, current, next)
}

/// Set the workspace to an explicit stable version, which must be greater than the current one: a release always raises the version.
pub(crate) fn set(context: &Context, target: &str) -> Result<Value> {
    let target = Version::parse(target)?;
    let packages = workspace_packages(context)?;
    let current = shared_version(&packages)?;
    set_workspace_version(context, &packages, current, target)
}

fn shared_version(packages: &[WorkspacePackage]) -> Result<Version> {
    let first = packages
        .first()
        .ok_or_else(|| Error::new("the workspace has no publishable packages"))?;
    let version = Version::parse(&first.version)?;
    for package in &packages[1..] {
        let package_version = Version::parse(&package.version)?;
        if package_version != version {
            return Err(Error::new(format!(
                "publishable workspace packages must share one version; {} is {}, while {} is {}",
                first.name, first.version, package.name, package.version
            )));
        }
    }
    Ok(version)
}

fn set_workspace_version(
    context: &Context,
    packages: &[WorkspacePackage],
    current: Version,
    target: Version,
) -> Result<Value> {
    set_workspace_version_using(context, packages, current, target, replace_file)
}

fn set_workspace_version_using(
    context: &Context,
    packages: &[WorkspacePackage],
    current: Version,
    target: Version,
    mut replace: impl FnMut(&Path, &str) -> Result<()>,
) -> Result<Value> {
    if target <= current {
        return Err(Error::new(format!(
            "new version {target} must be greater than the current workspace version {current}"
        )));
    }

    let package_names: HashSet<_> = packages
        .iter()
        .map(|package| package.name.as_str())
        .collect();
    let workspace = crate::lockfiles::metadata(context, None)?;
    let workspace_manifest = workspace.workspace_root.join("Cargo.toml");
    let manifests: BTreeSet<_> = std::iter::once(workspace_manifest.clone())
        .chain(
            workspace
                .packages
                .iter()
                .map(|package| package.manifest_path.clone()),
        )
        .collect();
    let publishable_manifests: HashSet<_> = packages
        .iter()
        .map(|package| PathBuf::from(&package.manifest_path))
        .collect();

    let mut updated = Vec::new();
    // Publishable packages take the new version, and so does any other member that inherits the workspace version.
    let mut bumped = HashSet::new();
    for path in manifests {
        let source = fs::read_to_string(&path)
            .map_err(|error| Error::new(format!("{}: {error}", path.display())))?;
        let mut document: DocumentMut = source
            .parse()
            .map_err(|error| Error::new(format!("{}: {error}", path.display())))?;
        if publishable_manifests.contains(&path) || inherits_workspace_version(&document) {
            bumped.insert(path.clone());
        }
        if publishable_manifests.contains(&path) {
            update_package_version(&mut document, current, target)?;
        }
        if path == workspace_manifest {
            update_workspace_version(&mut document, current, target)?;
        }
        update_local_dependency_versions(&mut document, target, &package_names);
        updated.push((path, document.to_string()));
    }
    let lockfiles = crate::lockfiles::plan(
        context,
        &workspace,
        &bumped,
        &current.to_string(),
        &target.to_string(),
    )?;

    for (path, contents) in updated.iter().chain(&lockfiles) {
        replace(path, contents)?;
    }

    crate::cargo_support::run_cargo(context, ["update", "--workspace"]).map_err(|error| {
        Error::new(format!(
            "updated Cargo versions, but could not update Cargo.lock: {error}"
        ))
    })?;

    Ok(json!({
        "previous_version": current.to_string(),
        "version": target.to_string(),
        "packages": packages.iter().map(|package| package.name.as_str()).collect::<Vec<_>>(),
        "manifests_updated": updated.iter().map(|(path, _)| path.display().to_string()).collect::<Vec<_>>(),
        "lockfiles_updated": lockfiles.iter().map(|(path, _)| path.display().to_string()).collect::<Vec<_>>(),
    }))
}

fn inherits_workspace_version(document: &DocumentMut) -> bool {
    document
        .get("package")
        .and_then(|package| package.get("version"))
        .and_then(Item::as_table_like)
        .and_then(|version| version.get("workspace"))
        .and_then(Item::as_bool)
        == Some(true)
}

fn update_package_version(
    document: &mut DocumentMut,
    current: Version,
    target: Version,
) -> Result<()> {
    let Some(version) = document
        .get_mut("package")
        .and_then(Item::as_table_like_mut)
        .and_then(|package| package.get_mut("version"))
    else {
        return Ok(());
    };
    if version.as_str() == Some(&current.to_string()) {
        replace_string(version, target.to_string());
    } else if version
        .as_table_like()
        .and_then(|table| table.get("workspace"))
        .and_then(Item::as_bool)
        == Some(true)
    {
        // This package inherits the version from [workspace.package].
    } else {
        return Err(Error::new(format!(
            "package version is not the expected workspace version {current}"
        )));
    }
    Ok(())
}

fn update_workspace_version(
    document: &mut DocumentMut,
    current: Version,
    target: Version,
) -> Result<()> {
    let Some(version) = document
        .get_mut("workspace")
        .and_then(Item::as_table_like_mut)
        .and_then(|workspace| workspace.get_mut("package"))
        .and_then(Item::as_table_like_mut)
        .and_then(|package| package.get_mut("version"))
    else {
        return Ok(());
    };
    if version.as_str() != Some(&current.to_string()) {
        return Err(Error::new(format!(
            "[workspace.package].version is not the expected workspace version {current}"
        )));
    }
    replace_string(version, target.to_string());
    Ok(())
}

// Cargo accepts every table in a manifest either as a `[header]` table or as an inline one, so the tables below are all read as `TableLike`.
fn update_local_dependency_versions(
    document: &mut DocumentMut,
    target: Version,
    package_names: &HashSet<&str>,
) {
    update_dependency_groups(document.as_table_mut(), target, package_names);

    if let Some(workspace) = document
        .get_mut("workspace")
        .and_then(Item::as_table_like_mut)
    {
        update_dependency_groups(workspace, target, package_names);
    }

    if let Some(targets) = document.get_mut("target").and_then(Item::as_table_like_mut) {
        for (_, configuration) in targets.iter_mut() {
            if let Some(configuration) = configuration.as_table_like_mut() {
                update_dependency_groups(configuration, target, package_names);
            }
        }
    }
}

fn update_dependency_groups(
    table: &mut dyn TableLike,
    target: Version,
    package_names: &HashSet<&str>,
) {
    for group_name in ["dependencies", "dev-dependencies", "build-dependencies"] {
        if let Some(group) = table.get_mut(group_name).and_then(Item::as_table_like_mut) {
            for (name, specification) in group.iter_mut() {
                if let Some(specification) = specification.as_table_like_mut() {
                    update_dependency(specification, name.get(), target, package_names);
                }
            }
        }
    }
}

fn update_dependency(
    dependency: &mut dyn TableLike,
    name: &str,
    target: Version,
    package_names: &HashSet<&str>,
) {
    let package_name = dependency
        .get("package")
        .and_then(Item::as_str)
        .unwrap_or(name);
    if package_names.contains(package_name)
        && let Some(version) = dependency.get_mut("version")
        && let Some(current) = version.as_str()
    {
        let requirement = bumped_requirement(current, target);
        replace_string(version, requirement);
    }
}

/// Replace the string in `item` with `replacement`, keeping the formatting around it, so that only the string changes in the manifest, whether it is in a `[header]` table or an inline one.
fn replace_string(item: &mut Item, replacement: String) {
    let decor = item
        .as_value()
        .map(|value| value.decor().clone())
        .unwrap_or_default();
    let mut replacement = TomlValue::from(replacement);
    *replacement.decor_mut() = decor;
    *item = Item::Value(replacement);
}

/// The requirement on a bumped workspace package: the new version, keeping a single leading `=`, `^`, `~`, or `>=` operator, so an exact pin between packages that must release together stays exact.
fn bumped_requirement(current: &str, target: Version) -> String {
    let current = current.trim();
    let operator = [">=", "=", "^", "~"]
        .into_iter()
        .find(|operator| current.starts_with(operator))
        .filter(|_| !current.contains(','))
        .unwrap_or_default();
    format!("{operator}{target}")
}

fn replace_file(path: &Path, contents: &str) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| Error::new(format!("{} has no parent directory", path.display())))?;
    let permissions = fs::metadata(path)?.permissions();
    let temporary = NamedTempFile::new_in(parent)?;
    replace_temporary_file(path, contents, permissions, temporary)
}

trait TemporaryReplacementFile: Write + Sized {
    fn set_permissions(&self, permissions: fs::Permissions) -> std::io::Result<()>;
    fn sync_all(&self) -> std::io::Result<()>;
    fn persist(self, path: &Path) -> std::io::Result<()>;
}

impl TemporaryReplacementFile for NamedTempFile {
    fn set_permissions(&self, permissions: fs::Permissions) -> std::io::Result<()> {
        self.as_file().set_permissions(permissions)
    }

    fn sync_all(&self) -> std::io::Result<()> {
        self.as_file().sync_all()
    }

    fn persist(self, path: &Path) -> std::io::Result<()> {
        NamedTempFile::persist(self, path)
            .map(|_| ())
            .map_err(|error| error.error)
    }
}

fn replace_temporary_file<T: TemporaryReplacementFile>(
    path: &Path,
    contents: &str,
    permissions: fs::Permissions,
    mut temporary: T,
) -> Result<()> {
    temporary.write_all(contents.as_bytes())?;
    temporary.set_permissions(permissions)?;
    temporary.sync_all()?;
    temporary.persist(path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{Environment, Project, shell_quote};

    fn fake_metadata(project: &Project, environment: &mut Environment, json: &str) {
        let path = project.write("metadata.json", json);
        let cargo = project.executable(
            "cargo-metadata",
            &format!("#!/bin/sh\ncat {}\n", shell_quote(&path)),
        );
        environment.set("CARGO", cargo.as_os_str());
    }

    fn workspace(project: &Project) {
        project.write(
            "Cargo.toml",
            "[workspace]\nmembers = [\"crates/alpha\", \"crates/beta\", \"bake\"]\nresolver = \"3\"\n\n[workspace.package]\nversion = \"1.2.3\"\nedition = \"2024\"\n\n[workspace.dependencies]\nbeta = { path = \"crates/beta\", version = \"1.2.3\" }\n",
        );
        project.write(
            "crates/alpha/Cargo.toml",
            "[package]\nname = \"alpha\"\nversion.workspace = true\nedition.workspace = true\n\n[dependencies]\nbeta.workspace = true\n",
        );
        project.write("crates/alpha/src/lib.rs", "// fixture\n");
        project.write(
            "crates/beta/Cargo.toml",
            "[package]\nname = \"beta\"\nversion.workspace = true\nedition.workspace = true\n",
        );
        project.write("crates/beta/src/lib.rs", "// fixture\n");
        project.write(
            "bake/Cargo.toml",
            "[package]\nname = \"build-tools\"\nversion = \"0.1.0\"\nedition = \"2024\"\npublish = false\n\n[dependencies]\nalpha = { path = \"../crates/alpha\", version = \"1.2.3\" }\n",
        );
        project.write("bake/src/lib.rs", "// fixture\n");
    }

    fn package(name: &str, version: &str) -> WorkspacePackage {
        WorkspacePackage {
            name: name.to_owned(),
            version: version.to_owned(),
            manifest_path: format!("{name}/Cargo.toml"),
        }
    }

    #[test]
    fn parses_only_stable_three_component_versions() {
        assert_eq!(
            Version::parse("1.23.4").unwrap(),
            Version {
                major: 1,
                minor: 23,
                patch: 4
            }
        );
        for invalid in [
            "",
            "1",
            "1.2",
            "1.2.3.4",
            "01.2.3",
            "1.02.3",
            "1.2.03",
            "1.2.3-rc.1",
            "18446744073709551616.0.0",
        ] {
            assert!(Version::parse(invalid).is_err(), "{invalid:?}");
        }
    }

    #[test]
    fn increments_version_components_and_reports_overflow() {
        let version = Version::parse("1.2.3").unwrap();
        assert_eq!(
            version.increment(Component::Patch).unwrap().to_string(),
            "1.2.4"
        );
        assert_eq!(
            version.increment(Component::Minor).unwrap().to_string(),
            "1.3.0"
        );
        assert_eq!(
            version.increment(Component::Major).unwrap().to_string(),
            "2.0.0"
        );
        assert!(
            Version::parse("18446744073709551615.0.0")
                .unwrap()
                .increment(Component::Major)
                .is_err()
        );
        assert!(
            Version::parse("0.18446744073709551615.0")
                .unwrap()
                .increment(Component::Minor)
                .is_err()
        );
        assert!(
            Version::parse("0.0.18446744073709551615")
                .unwrap()
                .increment(Component::Patch)
                .is_err()
        );
    }

    #[test]
    fn requires_all_publishable_packages_to_share_a_stable_version() {
        let packages = vec![package("first", "1.2.3"), package("second", "1.2.3")];
        assert_eq!(shared_version(&packages).unwrap().to_string(), "1.2.3");
        assert!(shared_version(&[package("first", "1.2.3"), package("second", "1.2.4")]).is_err());
        assert!(shared_version(&[]).is_err());
        assert!(shared_version(&[package("first", "invalid")]).is_err());
        assert!(
            shared_version(&[package("first", "1.2.3"), package("second", "invalid")]).is_err()
        );
    }

    #[test]
    fn propagates_workspace_version_metadata_and_increment_errors() {
        let mut environment = Environment::new();
        let project = Project::new();
        let root = project.root().to_string_lossy().into_owned();
        let invalid = serde_json::json!({
            "workspace_root": root,
            "packages": [{
                "name": "fixture",
                "version": "invalid",
                "manifest_path": project.root().join("Cargo.toml")
            }]
        });
        fake_metadata(&project, &mut environment, &invalid.to_string());
        assert!(workspace_version(&project.context()).is_err());

        let largest = serde_json::json!({
            "packages": [{
                "name": "fixture",
                "version": "0.0.18446744073709551615",
                "manifest_path": project.root().join("Cargo.toml")
            }]
        });
        fake_metadata(&project, &mut environment, &largest.to_string());
        assert!(
            increment(&project.context(), Component::Patch)
                .unwrap_err()
                .to_string()
                .contains("too large to increment")
        );
    }

    #[test]
    fn updates_explicit_and_workspace_inherited_package_versions() {
        let mut document: DocumentMut = "[package]\nversion = \"1.2.3\"\n".parse().unwrap();
        update_package_version(
            &mut document,
            Version::parse("1.2.3").unwrap(),
            Version::parse("1.2.4").unwrap(),
        )
        .unwrap();
        assert_eq!(document["package"]["version"].as_str(), Some("1.2.4"));

        let mut inherited: DocumentMut = "[package]\nversion.workspace = true\n".parse().unwrap();
        update_package_version(
            &mut inherited,
            Version::parse("1.2.3").unwrap(),
            Version::parse("1.2.4").unwrap(),
        )
        .unwrap();
        assert_eq!(
            inherited["package"]["version"]["workspace"].as_bool(),
            Some(true)
        );
    }

    #[test]
    fn updates_workspace_and_matching_local_dependency_versions() {
        let source = "[package]\nname = \"first\"\nversion = \"0.1.0\"\n\n[dependencies]\nalias = { package = \"second\", version = \"0.1.0\", path = \"../second\" }\nunrelated = { package = \"other\", version = \"3.0.0\" }\n\n[dev-dependencies]\nsecond-string = \"0.1.0\"\n\n[workspace.package]\nversion = \"0.1.0\"\n\n[workspace.dependencies]\nsecond = { version = \"0.1.0\", path = \"second\" }\n\n[target]\ninvalid-configuration = \"not a table\"\n\n[target.'cfg(unix)'.dependencies]\nsecond-target = { package = \"second\", version = \"0.1.0\", path = \"second\" }\n";
        let mut document: DocumentMut = source.parse().unwrap();
        let current = Version::parse("0.1.0").unwrap();
        let target = Version::parse("0.2.0").unwrap();

        update_package_version(&mut document, current, target).unwrap();
        update_workspace_version(&mut document, current, target).unwrap();
        update_local_dependency_versions(&mut document, target, &HashSet::from(["second"]));

        assert_eq!(document["package"]["version"].as_str(), Some("0.2.0"));
        assert_eq!(
            document["workspace"]["package"]["version"].as_str(),
            Some("0.2.0")
        );
        assert_eq!(
            document["dependencies"]["alias"]["version"].as_str(),
            Some("0.2.0")
        );
        assert_eq!(
            document["dependencies"]["unrelated"]["version"].as_str(),
            Some("3.0.0")
        );
        assert_eq!(
            document["dev-dependencies"]["second-string"].as_str(),
            Some("0.1.0")
        );
        assert_eq!(
            document["workspace"]["dependencies"]["second"]["version"].as_str(),
            Some("0.2.0")
        );
        assert_eq!(
            document["target"]["cfg(unix)"]["dependencies"]["second-target"]["version"].as_str(),
            Some("0.2.0")
        );
    }

    #[test]
    fn bumped_requirements_keep_their_operator() {
        let target = Version::parse("0.2.0").unwrap();
        for (current, expected) in [
            ("0.1.0", "0.2.0"),
            ("=0.1.0", "=0.2.0"),
            (" = 0.1.0", "=0.2.0"),
            ("^0.1", "^0.2.0"),
            ("~0.1.0", "~0.2.0"),
            (">=0.1.0", ">=0.2.0"),
            (">=0.1.0, <0.2.0", "0.2.0"),
        ] {
            assert_eq!(bumped_requirement(current, target), expected, "{current}");
        }

        let source = "[dependencies]\nmacros = { version = \"=0.1.0\", path = \"macros\" }\n\n[dev-dependencies.macros]\nversion = \"=0.1.0\"\npath = \"macros\"\n";
        let mut document: DocumentMut = source.parse().unwrap();
        update_local_dependency_versions(&mut document, target, &HashSet::from(["macros"]));
        assert_eq!(
            document["dependencies"]["macros"]["version"].as_str(),
            Some("=0.2.0")
        );
        assert_eq!(
            document["dev-dependencies"]["macros"]["version"].as_str(),
            Some("=0.2.0")
        );
    }

    #[test]
    fn increments_and_sets_shared_workspace_versions_in_cargo_manifests() {
        let mut environment = Environment::new();
        let project = Project::new();
        workspace(&project);
        project.cargo_proxy(&mut environment, None);
        let context = project.context();

        assert_eq!(workspace_version(&context).unwrap().to_string(), "1.2.3");
        assert_eq!(
            increment(&context, Component::Patch).unwrap()["version"],
            "1.2.4"
        );
        assert_eq!(
            increment(&context, Component::Minor).unwrap()["version"],
            "1.3.0"
        );
        assert_eq!(
            increment(&context, Component::Major).unwrap()["version"],
            "2.0.0"
        );
        assert_eq!(set(&context, "2.4.0").unwrap()["version"], "2.4.0");

        let workspace_manifest = fs::read_to_string(project.root().join("Cargo.toml")).unwrap();
        let dependency_manifest =
            fs::read_to_string(project.root().join("bake/Cargo.toml")).unwrap();
        assert!(workspace_manifest.contains("version = \"2.4.0\""));
        assert!(workspace_manifest.contains("version = \"2.4.0\" }"));
        assert!(dependency_manifest.contains("version = \"2.4.0\""));
        assert!(project.cargo_arguments().contains("update --workspace"));
    }

    #[test]
    fn rejects_non_increasing_versions_before_mutating_the_workspace() {
        let mut environment = Environment::new();
        let project = Project::new();
        workspace(&project);
        project.cargo_proxy(&mut environment, None);
        let context = project.context();

        for requested in ["1.2.2", "1.2", "1.2.3-rc.1"] {
            assert!(set(&context, requested).is_err(), "{requested}");
        }
        // A release always raises the version, so the current one is refused.
        let manifest = fs::read_to_string(project.root().join("Cargo.toml")).unwrap();
        assert!(
            set(&context, "1.2.3")
                .unwrap_err()
                .to_string()
                .contains("must be greater than the current workspace version 1.2.3")
        );
        assert_eq!(
            fs::read_to_string(project.root().join("Cargo.toml")).unwrap(),
            manifest
        );
        assert!(increment(&context, Component::Patch).is_ok());
    }

    #[test]
    fn reports_a_failed_lockfile_update_after_changing_manifest_versions() {
        let mut environment = Environment::new();
        let project = Project::new();
        workspace(&project);
        project.cargo_proxy(&mut environment, Some("update"));

        let error = increment(&project.context(), Component::Patch).unwrap_err();
        assert!(error.to_string().contains("could not update Cargo.lock"));
        assert!(
            fs::read_to_string(project.root().join("Cargo.toml"))
                .unwrap()
                .contains("version = \"1.2.4\"")
        );
    }

    #[test]
    fn validates_manifest_update_inputs_and_dependency_forms() {
        let current = Version::parse("1.2.3").unwrap();
        let target = Version::parse("1.2.4").unwrap();

        let mut absent_package: DocumentMut = "[workspace]\nmembers = []\n".parse().unwrap();
        update_package_version(&mut absent_package, current, target).unwrap();
        let mut missing_version: DocumentMut = "[package]\nname = \"fixture\"\n".parse().unwrap();
        update_package_version(&mut missing_version, current, target).unwrap();
        let mut mismatched: DocumentMut = "[package]\nversion = \"1.2.2\"\n".parse().unwrap();
        assert!(update_package_version(&mut mismatched, current, target).is_err());

        let mut no_workspace_version: DocumentMut = "[workspace]\nmembers = []\n".parse().unwrap();
        update_workspace_version(&mut no_workspace_version, current, target).unwrap();
        let mut wrong_workspace_version: DocumentMut = "[workspace.package]\nversion = \"1.2.2\"\n"
            .parse()
            .unwrap();
        assert!(update_workspace_version(&mut wrong_workspace_version, current, target).is_err());
        for source in [
            "[workspace]\npackage = { version = \"1.2.3\", edition = \"2024\" }\n",
            "workspace = { package = { version = \"1.2.3\", edition = \"2024\" } }\n",
        ] {
            let mut inline: DocumentMut = source.parse().unwrap();
            update_workspace_version(&mut inline, current, target).unwrap();
            assert_eq!(inline.to_string(), source.replace("1.2.3", "1.2.4"));
        }

        let source = "[dependencies.alias]\npackage = \"second\"\nversion = \"1.2.3\"\npath = \"second\"\n\n[dev-dependencies]\nsecond = { version = \"1.2.3\", path = \"second\" }\n\n[build-dependencies]\nsecond = { version = \"1.2.3\", path = \"second\" }\n";
        let mut document: DocumentMut = source.parse().unwrap();
        update_local_dependency_versions(&mut document, target, &HashSet::from(["second"]));
        assert_eq!(
            document["dependencies"]["alias"]["version"].as_str(),
            Some("1.2.4")
        );
        assert_eq!(
            document["dev-dependencies"]["second"]["version"].as_str(),
            Some("1.2.4")
        );
        assert_eq!(
            document["build-dependencies"]["second"]["version"].as_str(),
            Some("1.2.4")
        );
    }

    /// A manifest table: its key, its values, with `{v}` standing for the version, and its tables.
    struct ManifestTable {
        key: &'static str,
        values: &'static [(&'static str, &'static str)],
        tables: Vec<ManifestTable>,
    }

    /// How a table is spelled: inline, with every table in it inline too, or as a `[header]` table, with a spelling for each of its tables.
    #[derive(Clone)]
    enum Spelling {
        Inline,
        Header(Vec<Spelling>),
    }

    fn table(
        key: &'static str,
        values: &'static [(&'static str, &'static str)],
        tables: Vec<ManifestTable>,
    ) -> ManifestTable {
        ManifestTable {
            key,
            values,
            tables,
        }
    }

    /// Every way to spell `table` as a `[header]` table: a spelling for each of its tables.
    fn header_spellings(table: &ManifestTable) -> Vec<Vec<Spelling>> {
        let mut headers = vec![Vec::new()];
        for child in &table.tables {
            let child_spellings: Vec<_> = std::iter::once(Spelling::Inline)
                .chain(header_spellings(child).into_iter().map(Spelling::Header))
                .collect();
            headers = headers
                .into_iter()
                .flat_map(|prefix: Vec<Spelling>| {
                    child_spellings.iter().map(move |spelling| {
                        let mut spelled = prefix.clone();
                        spelled.push(spelling.clone());
                        spelled
                    })
                })
                .collect();
        }
        headers
    }

    /// The manifest text for a table, either with the usual spacing or `compact`, with no spaces in inline tables and a comment after each value in a `[header]` table.
    struct Style {
        compact: bool,
        version: &'static str,
    }

    impl Style {
        fn value(&self, value: &str) -> String {
            value.replace("{v}", self.version)
        }

        fn inline_table(&self, table: &ManifestTable) -> String {
            let assign = if self.compact { "=" } else { " = " };
            let entries: Vec<_> = table
                .values
                .iter()
                .map(|(key, value)| format!("{key}{assign}{}", self.value(value)))
                .chain(
                    table
                        .tables
                        .iter()
                        .map(|child| format!("{}{assign}{}", child.key, self.inline_table(child))),
                )
                .collect();
            if self.compact {
                format!("{{{}}}", entries.join(","))
            } else {
                format!("{{ {} }}", entries.join(", "))
            }
        }

        fn header_table(
            &self,
            table: &ManifestTable,
            path: &str,
            spellings: &[Spelling],
            manifest: &mut String,
        ) {
            let comment = if self.compact { " # kept" } else { "" };
            if !path.is_empty() {
                manifest.push_str(&format!("[{path}]\n"));
            }
            for (key, value) in table.values {
                manifest.push_str(&format!("{key} = {}{comment}\n", self.value(value)));
            }
            let children = table.tables.iter().zip(spellings);
            for (child, spelling) in children.clone() {
                if let Spelling::Inline = spelling {
                    manifest.push_str(&format!(
                        "{} = {}{comment}\n",
                        child.key,
                        self.inline_table(child)
                    ));
                }
            }
            for (child, spelling) in children {
                if let Spelling::Header(spellings) = spelling {
                    let path = match path {
                        "" => child.key.to_owned(),
                        _ => format!("{path}.{}", child.key),
                    };
                    self.header_table(child, &path, spellings, manifest);
                }
            }
        }
    }

    #[test]
    fn bumps_versions_in_every_mix_of_header_and_inline_tables() {
        let dependency = |key, values| table(key, values, Vec::new());
        let manifest = table(
            "",
            &[],
            vec![
                table(
                    "package",
                    &[("name", "\"first\""), ("version", "\"{v}\"")],
                    Vec::new(),
                ),
                table(
                    "dependencies",
                    &[],
                    vec![
                        dependency(
                            "alias",
                            &[("package", "\"second\""), ("version", "\"{v}\"")],
                        ),
                        dependency(
                            "unrelated",
                            &[("package", "\"other\""), ("version", "\"3.0.0\"")],
                        ),
                    ],
                ),
                table(
                    "dev-dependencies",
                    &[],
                    vec![dependency(
                        "second",
                        &[("version", "\"={v}\""), ("path", "\"../second\"")],
                    )],
                ),
                table(
                    "build-dependencies",
                    &[],
                    vec![dependency("second", &[("version", "\"~{v}\"")])],
                ),
                table(
                    "workspace",
                    &[],
                    vec![
                        table("package", &[("version", "\"{v}\"")], Vec::new()),
                        table(
                            "dependencies",
                            &[],
                            vec![dependency(
                                "second",
                                &[("version", "\"{v}\""), ("path", "\"second\"")],
                            )],
                        ),
                    ],
                ),
                table(
                    "target",
                    &[],
                    vec![table(
                        "'cfg(unix)'",
                        &[],
                        vec![table(
                            "dependencies",
                            &[],
                            vec![dependency(
                                "second-target",
                                &[("package", "\"second\""), ("version", "\">={v}\"")],
                            )],
                        )],
                    )],
                ),
            ],
        );
        let current = Version::parse("0.1.0").unwrap();
        let target = Version::parse("0.2.0").unwrap();

        let mut count = 0;
        // The document itself is always a header table.
        for (spellings, compact) in header_spellings(&manifest)
            .into_iter()
            .flat_map(|spellings| [(spellings.clone(), false), (spellings, true)])
        {
            let [source, expected] = ["0.1.0", "0.2.0"].map(|version| {
                let mut text = String::new();
                Style { compact, version }.header_table(&manifest, "", &spellings, &mut text);
                text
            });
            let mut document: DocumentMut = source.parse().unwrap();
            update_package_version(&mut document, current, target).unwrap();
            update_workspace_version(&mut document, current, target).unwrap();
            update_local_dependency_versions(&mut document, target, &HashSet::from(["second"]));
            assert_eq!(document.to_string(), expected, "from:\n{source}");
            count += 1;
        }
        assert_eq!(count, 2 * 3150);
    }

    #[test]
    fn reports_missing_manifest_files() {
        let project = Project::new();
        assert!(replace_file(&project.root().join("missing.toml"), "data").is_err());
        assert!(replace_file(Path::new(""), "data").is_err());

        let directory = project.root().join("manifest-directory");
        fs::create_dir(&directory).unwrap();
        assert!(replace_file(&directory, "data").is_err());
        assert!(directory.is_dir());
    }

    #[test]
    fn propagates_temporary_manifest_replacement_failures() {
        #[derive(Clone, Copy)]
        enum Failure {
            Write,
            Permissions,
            Sync,
            Persist,
            Pass,
        }

        struct FailingFile(Failure);

        impl Write for FailingFile {
            fn write(&mut self, contents: &[u8]) -> std::io::Result<usize> {
                if matches!(self.0, Failure::Write) {
                    Err(std::io::Error::other("injected write failure"))
                } else {
                    Ok(contents.len())
                }
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        impl TemporaryReplacementFile for FailingFile {
            fn set_permissions(&self, _permissions: fs::Permissions) -> std::io::Result<()> {
                if matches!(self.0, Failure::Permissions) {
                    Err(std::io::Error::other("injected permissions failure"))
                } else {
                    Ok(())
                }
            }

            fn sync_all(&self) -> std::io::Result<()> {
                if matches!(self.0, Failure::Sync) {
                    Err(std::io::Error::other("injected sync failure"))
                } else {
                    Ok(())
                }
            }

            fn persist(self, _path: &Path) -> std::io::Result<()> {
                if matches!(self.0, Failure::Persist) {
                    Err(std::io::Error::other("injected persist failure"))
                } else {
                    Ok(())
                }
            }
        }

        let permissions = fs::metadata(std::env::temp_dir()).unwrap().permissions();
        for (failure, expected) in [
            (Failure::Write, "write"),
            (Failure::Permissions, "permissions"),
            (Failure::Sync, "sync"),
            (Failure::Persist, "persist"),
        ] {
            assert!(
                replace_temporary_file(
                    Path::new("unused"),
                    "contents",
                    permissions.clone(),
                    FailingFile(failure),
                )
                .unwrap_err()
                .to_string()
                .contains(expected)
            );
        }
        let mut passing_file = FailingFile(Failure::Pass);
        passing_file.flush().unwrap();
        assert!(
            replace_temporary_file(Path::new("unused"), "contents", permissions, passing_file,)
                .is_ok()
        );
    }

    #[cfg(unix)]
    #[test]
    fn reports_a_temporary_file_creation_failure_in_a_read_only_directory() {
        use std::os::unix::fs::PermissionsExt;

        let project = Project::new();
        let path = project.write("Cargo.toml", "[package]\nversion = \"1.2.3\"\n");
        let mut permissions = fs::metadata(project.root()).unwrap().permissions();
        permissions.set_mode(0o500);
        fs::set_permissions(project.root(), permissions).unwrap();
        let result = replace_file(&path, "updated");
        let mut permissions = fs::metadata(project.root()).unwrap().permissions();
        permissions.set_mode(0o700);
        fs::set_permissions(project.root(), permissions).unwrap();

        assert!(result.is_err());
    }

    #[test]
    fn rejects_a_non_increasing_target_even_when_called_internally() {
        let project = Project::new();
        let current = Version::parse("1.2.3").unwrap();
        assert!(
            set_workspace_version(
                &project.context(),
                &[package("fixture", "1.2.3")],
                current,
                current,
            )
            .unwrap_err()
            .to_string()
            .contains("must be greater")
        );
    }

    #[test]
    fn reports_workspace_metadata_errors_and_missing_manifest_fields() {
        let mut environment = Environment::new();
        let project = Project::new();
        let failed = project.executable(
            "cargo-failed",
            "#!/bin/sh\necho metadata-denied >&2\nexit 4\n",
        );
        environment.set("CARGO", failed.as_os_str());
        assert!(
            crate::lockfiles::metadata(&project.context(), None)
                .map(drop)
                .unwrap_err()
                .to_string()
                .contains("metadata-denied")
        );

        let missing_cargo = project.root().join("missing-cargo");
        environment.set("CARGO", missing_cargo.as_os_str());
        assert!(crate::lockfiles::metadata(&project.context(), None).is_err());

        for (metadata, expected) in [
            ("not json", "could not parse Cargo metadata"),
            (r#"{"packages":[]}"#, "workspace root"),
            (r#"{"workspace_root":"/tmp"}"#, "packages array"),
            (
                r#"{"workspace_root":"/tmp","packages":[{}]}"#,
                "no manifest path",
            ),
            (
                r#"{"workspace_root":"/tmp","packages":[{"manifest_path":"/tmp/Cargo.toml"}]}"#,
                "no name",
            ),
        ] {
            fake_metadata(&project, &mut environment, metadata);
            assert!(
                crate::lockfiles::metadata(&project.context(), None)
                    .map(drop)
                    .unwrap_err()
                    .to_string()
                    .contains(expected)
            );
        }
    }

    #[test]
    fn discovers_workspace_manifests_using_cargo_from_path() {
        let mut environment = Environment::new();
        environment.remove("CARGO");
        let project = Project::new();
        workspace(&project);

        let metadata = crate::lockfiles::metadata(&project.context(), None).unwrap();

        assert_eq!(metadata.packages.len(), 3);
        assert_eq!(
            metadata.workspace_root,
            fs::canonicalize(project.root()).unwrap()
        );
        let alpha = metadata
            .packages
            .iter()
            .find(|package| package.name == "alpha")
            .unwrap();
        assert_eq!(
            alpha.path_dependencies,
            [fs::canonicalize(project.root().join("crates/beta")).unwrap()]
        );
    }

    #[test]
    fn reports_manifest_read_parse_and_version_mismatch_errors() {
        let mut environment = Environment::new();
        let project = Project::new();
        let workspace_root = project.root().to_string_lossy().into_owned();

        let no_workspace_root = serde_json::json!({
            "packages": [{
                "name": "fixture",
                "version": "1.2.3",
                "manifest_path": project.root().join("Cargo.toml")
            }]
        });
        fake_metadata(&project, &mut environment, &no_workspace_root.to_string());
        assert!(set(&project.context(), "1.2.4").is_err());

        let missing = serde_json::json!({"workspace_root": workspace_root, "packages": []});
        fake_metadata(&project, &mut environment, &missing.to_string());
        assert!(
            set_workspace_version(
                &project.context(),
                &[package("fixture", "1.2.3")],
                Version::parse("1.2.3").unwrap(),
                Version::parse("1.2.4").unwrap(),
            )
            .is_err()
        );

        project.write("Cargo.toml", "this is not TOML = [\n");
        assert!(
            set_workspace_version(
                &project.context(),
                &[package("fixture", "1.2.3")],
                Version::parse("1.2.3").unwrap(),
                Version::parse("1.2.4").unwrap(),
            )
            .is_err()
        );

        project.write(
            "Cargo.toml",
            "[workspace]\nmembers = [\"crates/alpha\"]\nresolver = \"3\"\n",
        );
        project.write(
            "crates/alpha/Cargo.toml",
            "[package]\nname = \"alpha\"\nversion = \"1.2.2\"\nedition = \"2024\"\n",
        );
        let metadata = serde_json::json!({
            "workspace_root": workspace_root,
            "packages": [{"name": "alpha", "manifest_path": project.root().join("crates/alpha/Cargo.toml")}]
        });
        fake_metadata(&project, &mut environment, &metadata.to_string());
        assert!(
            set_workspace_version(
                &project.context(),
                &[WorkspacePackage {
                    name: "alpha".to_owned(),
                    version: "1.2.3".to_owned(),
                    manifest_path: project
                        .root()
                        .join("crates/alpha/Cargo.toml")
                        .display()
                        .to_string(),
                }],
                Version::parse("1.2.3").unwrap(),
                Version::parse("1.2.4").unwrap(),
            )
            .unwrap_err()
            .to_string()
            .contains("package version is not the expected")
        );
    }

    #[test]
    fn propagates_workspace_and_manifest_replacement_errors() {
        let mut environment = Environment::new();
        let project = Project::new();
        workspace(&project);
        let workspace_root = project.root().to_string_lossy().into_owned();
        let metadata = serde_json::json!({
            "workspace_root": workspace_root,
            "packages": [
                {"name": "alpha", "version": "1.2.3", "manifest_path": project.root().join("crates/alpha/Cargo.toml")},
                {"name": "beta", "version": "1.2.3", "manifest_path": project.root().join("crates/beta/Cargo.toml")}
            ]
        });
        fake_metadata(&project, &mut environment, &metadata.to_string());

        let packages = [package("alpha", "1.2.3"), package("beta", "1.2.3")];
        assert!(
            set_workspace_version_using(
                &project.context(),
                &packages,
                Version::parse("1.2.3").unwrap(),
                Version::parse("1.2.4").unwrap(),
                |_, _| Err(Error::new("injected replacement failure")),
            )
            .unwrap_err()
            .to_string()
            .contains("injected replacement failure")
        );

        let mut root = fs::read_to_string(project.root().join("Cargo.toml")).unwrap();
        root = root.replace("version = \"1.2.3\"", "version = \"9.9.9\"");
        project.write("Cargo.toml", &root);
        assert!(
            set_workspace_version(
                &project.context(),
                &packages,
                Version::parse("1.2.3").unwrap(),
                Version::parse("1.2.4").unwrap(),
            )
            .unwrap_err()
            .to_string()
            .contains("workspace.package].version")
        );
    }
}
