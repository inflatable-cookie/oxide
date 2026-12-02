//! The workspace Cargo selects for a package, decided from the manifests in the
//! uploaded tree. The machine runs Cargo on that tree, so the decision reads
//! what the upload holds: an ignored manifest is not uploaded, and no local
//! Cargo runs, so the requested toolchain never has to be installed or parse
//! the manifest.
//!
//! The rule follows Cargo's. An explicit `package.workspace` names the root. A
//! package that is itself a workspace is its own root. Otherwise the nearest
//! ancestor with a `[workspace]` table takes the package when it is one of that
//! workspace's members, and excludes it when `exclude` names it. A member is a
//! package the `members` globs list, or a path dependency of a member that sits
//! under the workspace directory, transitively, as Cargo adds them. A package
//! that is neither is refused.

use super::source;
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Deserialize)]
struct Manifest {
    package: Option<Package>,
    workspace: Option<Workspace>,
    #[serde(flatten)]
    sections: Sections,
    #[serde(default)]
    target: BTreeMap<String, Sections>,
}

#[derive(Deserialize)]
struct Package {
    workspace: Option<String>,
}

#[derive(Default, Deserialize)]
struct Workspace {
    #[serde(default)]
    members: Vec<String>,
    #[serde(default)]
    exclude: Vec<String>,
    #[serde(default)]
    dependencies: BTreeMap<String, Dependency>,
}

/// The three dependency tables a package declares, top-level or per target.
#[derive(Default, Deserialize)]
struct Sections {
    #[serde(default)]
    dependencies: BTreeMap<String, Dependency>,
    #[serde(default, rename = "dev-dependencies")]
    dev_dependencies: BTreeMap<String, Dependency>,
    #[serde(default, rename = "build-dependencies")]
    build_dependencies: BTreeMap<String, Dependency>,
}

/// A dependency as written: a version string, or a table that may carry a
/// `path` or inherit one from the workspace.
#[derive(Deserialize)]
#[serde(untagged)]
enum Dependency {
    /// Read only so that a version string parses; it names no path.
    Version(#[allow(dead_code)] String),
    Detailed(Detail),
}

#[derive(Default, Deserialize)]
struct Detail {
    path: Option<String>,
    #[serde(default)]
    workspace: bool,
}

/// How a workspace at some root takes a package below it.
#[derive(Debug, Eq, PartialEq)]
enum Standing {
    Member,
    Excluded,
    Neither,
}

/// The directory, relative to the checkout root (`""` for the root), of the
/// workspace Cargo selects for the package whose manifest is at `manifest`.
/// Cargo reads its lock beside that directory.
pub(super) fn root_of(tree: &source::Tree<'_>, manifest: &str) -> Result<String, String> {
    let manifest = resolve("", manifest)?;
    let package = parent_of(&manifest).unwrap_or_default();
    let parsed = read(tree, &manifest)?
        .ok_or_else(|| format!("cannot place {manifest}: it is not in the uploaded tree"))?;
    if let Some(named) = parsed.package.as_ref().and_then(|p| p.workspace.as_deref()) {
        let root = resolve(&package, named)?;
        let workspace = read(tree, &join(&root, "Cargo.toml"))?
            .and_then(|manifest| manifest.workspace)
            .ok_or_else(|| cannot_place(&manifest, &format!("{named} names no workspace")))?;
        let members = members_of(tree, &root, &workspace)?;
        return match standing(&members, &root, &package, &workspace)? {
            Standing::Member => Ok(root),
            _ => Err(cannot_place(
                &manifest,
                "the workspace it names does not include it",
            )),
        };
    }
    if parsed.workspace.is_some() {
        return Ok(package);
    }
    let mut ancestor = package.clone();
    while let Some(up) = parent_of(&ancestor) {
        ancestor = up;
        let Some(workspace) =
            read(tree, &join(&ancestor, "Cargo.toml"))?.and_then(|manifest| manifest.workspace)
        else {
            continue;
        };
        let members = members_of(tree, &ancestor, &workspace)?;
        return match standing(&members, &ancestor, &package, &workspace)? {
            Standing::Member => Ok(ancestor),
            Standing::Excluded => Ok(package),
            Standing::Neither => Err(cannot_place(
                &manifest,
                "its workspace neither includes nor excludes it",
            )),
        };
    }
    Ok(package)
}

fn cannot_place(manifest: &str, reason: &str) -> String {
    format!("cannot place {manifest} in a workspace: {reason}")
}

/// Cargo's view of `dir` under the workspace at `root`. The workspace's own
/// package is always a member. Exclusion wins over membership.
fn standing(
    members: &BTreeSet<String>,
    root: &str,
    dir: &str,
    workspace: &Workspace,
) -> Result<Standing, String> {
    if root == dir {
        return Ok(Standing::Member);
    }
    if excluded(root, dir, workspace)? {
        return Ok(Standing::Excluded);
    }
    Ok(if members.contains(dir) {
        Standing::Member
    } else {
        Standing::Neither
    })
}

fn excluded(root: &str, dir: &str, workspace: &Workspace) -> Result<bool, String> {
    matches_any(&workspace.exclude, &relative(root, dir))
}

/// The directories Cargo takes as members of the workspace at `root`: the root
/// itself, the packages the `members` globs list and `exclude` does not, and the
/// path dependencies of those, transitively. Cargo adds a path dependency only
/// while it sits under the root and is not excluded, and reads it only from a
/// member.
fn members_of(
    tree: &source::Tree<'_>,
    root: &str,
    workspace: &Workspace,
) -> Result<BTreeSet<String>, String> {
    let mut members = BTreeSet::from([root.to_owned()]);
    let mut queue = vec![root.to_owned()];
    for manifest in tree.manifests()? {
        let dir = parent_of(&manifest).unwrap_or_default();
        if dir == root || !within(&dir, root) {
            continue;
        }
        if matches_any(&workspace.members, &relative(root, &dir))?
            && !excluded(root, &dir, workspace)?
            && members.insert(dir.clone())
        {
            queue.push(dir);
        }
    }
    while let Some(dir) = queue.pop() {
        let manifest = read(tree, &join(&dir, "Cargo.toml"))?.ok_or_else(|| {
            format!("{dir} is a workspace member with no Cargo.toml in the upload")
        })?;
        for path in manifest.path_dependencies(&dir, root, &workspace.dependencies) {
            if !within(&path, root)
                || excluded(root, &path, workspace)?
                || !members.insert(path.clone())
            {
                continue;
            }
            if !tree.holds(&join(&path, "Cargo.toml"))? {
                return Err(format!(
                    "path dependency {path} has no Cargo.toml in the upload"
                ));
            }
            queue.push(path);
        }
    }
    Ok(members)
}

impl Manifest {
    /// The directories of the path dependencies this package declares in any
    /// section, normal, dev, build, or per target. A workspace-inherited one
    /// takes its path from `[workspace.dependencies]`, relative to the root. A
    /// path that leaves the checkout is not in the upload, so it is skipped.
    fn path_dependencies(
        &self,
        dir: &str,
        root: &str,
        inherited: &BTreeMap<String, Dependency>,
    ) -> Vec<String> {
        let tables = std::iter::once(&self.sections).chain(self.target.values());
        tables
            .flat_map(|sections| {
                [
                    &sections.dependencies,
                    &sections.dev_dependencies,
                    &sections.build_dependencies,
                ]
            })
            .flat_map(|table| table.iter())
            .filter_map(|(name, dependency)| match dependency {
                Dependency::Detailed(Detail {
                    path: Some(path), ..
                }) => normalize(dir, path),
                Dependency::Detailed(Detail {
                    workspace: true, ..
                }) => match inherited.get(name) {
                    Some(Dependency::Detailed(Detail {
                        path: Some(path), ..
                    })) => normalize(root, path),
                    _ => None,
                },
                _ => None,
            })
            .collect()
    }
}

/// The manifest at `path` in the uploaded tree, or `None` when the tree does
/// not hold it. A manifest the tree holds must parse.
fn read(tree: &source::Tree<'_>, path: &str) -> Result<Option<Manifest>, String> {
    let Some(text) = tree.text(path)? else {
        return Ok(None);
    };
    basic_toml::from_str(&text)
        .map(Some)
        .map_err(|error| format!("cannot read {path}: {error}"))
}

/// `relative` joined onto `dir`, with `.` and `..` resolved. A path that
/// leaves the checkout is refused: the upload holds nothing above its root.
fn resolve(dir: &str, relative: &str) -> Result<String, String> {
    normalize(dir, relative).ok_or_else(|| format!("{relative} leaves the checkout"))
}

/// [`resolve`] without the refusal: `None` when the path leaves the checkout.
fn normalize(dir: &str, relative: &str) -> Option<String> {
    let mut parts = components(dir);
    for part in relative.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            name => parts.push(name),
        }
    }
    Some(parts.join("/"))
}

fn components(path: &str) -> Vec<&str> {
    path.split('/').filter(|part| !part.is_empty()).collect()
}

/// Whether `path` is `root` or sits under it.
fn within(path: &str, root: &str) -> bool {
    components(path).starts_with(&components(root))
}

/// The directory above `path`, or `None` at the root.
fn parent_of(path: &str) -> Option<String> {
    if path.is_empty() {
        return None;
    }
    Some(
        path.rsplit_once('/')
            .map_or("", |(parent, _)| parent)
            .to_owned(),
    )
}

fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_owned()
    } else {
        format!("{dir}/{name}")
    }
}

/// `to` as seen from the directory `from`, both relative to the root.
fn relative(from: &str, to: &str) -> String {
    let from = components(from);
    let to = components(to);
    let common = from
        .iter()
        .zip(&to)
        .take_while(|(left, right)| left == right)
        .count();
    let mut parts = vec![".."; from.len() - common];
    parts.extend(&to[common..]);
    parts.join("/")
}

fn matches_any(patterns: &[String], path: &str) -> Result<bool, String> {
    for pattern in patterns {
        if matches(pattern, path)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether a workspace member or exclusion `pattern` names `path`. Patterns
/// match component by component: `*`, `?`, `[...]` within a component, and
/// `**` for any number of components.
fn matches(pattern: &str, path: &str) -> Result<bool, String> {
    let pattern: Vec<&str> = components(pattern)
        .into_iter()
        .filter(|part| *part != ".")
        .collect();
    segments(&pattern, &components(path))
}

fn segments(pattern: &[&str], path: &[&str]) -> Result<bool, String> {
    match pattern.split_first() {
        None => Ok(path.is_empty()),
        Some((&"**", rest)) => {
            for skip in 0..=path.len() {
                if segments(rest, &path[skip..])? {
                    return Ok(true);
                }
            }
            Ok(false)
        }
        Some((first, rest)) => match path.split_first() {
            Some((name, tail)) => Ok(component(first, name)? && segments(rest, tail)?),
            None => Ok(false),
        },
    }
}

fn component(pattern: &str, name: &str) -> Result<bool, String> {
    let pattern: Vec<char> = pattern.chars().collect();
    let name: Vec<char> = name.chars().collect();
    within_name(&pattern, &name)
}

fn within_name(pattern: &[char], name: &[char]) -> Result<bool, String> {
    match pattern.first() {
        None => Ok(name.is_empty()),
        Some('*') => {
            for skip in 0..=name.len() {
                if within_name(&pattern[1..], &name[skip..])? {
                    return Ok(true);
                }
            }
            Ok(false)
        }
        Some('?') => Ok(!name.is_empty() && within_name(&pattern[1..], &name[1..])?),
        Some('[') => {
            let close = pattern
                .iter()
                .skip(1)
                .position(|character| *character == ']')
                .ok_or("a workspace pattern has an unclosed [")?
                + 1;
            let accepted = name
                .first()
                .is_some_and(|character| in_class(&pattern[1..close], *character));
            Ok(accepted && within_name(&pattern[close + 1..], &name[1..])?)
        }
        Some(character) => {
            Ok(name.first() == Some(character) && within_name(&pattern[1..], &name[1..])?)
        }
    }
}

/// Whether `character` is in a bracket class body, such as `a-z` or `!0-9`.
fn in_class(class: &[char], character: char) -> bool {
    let (negated, class) = match class.first() {
        Some('!' | '^') => (true, &class[1..]),
        _ => (false, class),
    };
    let mut found = false;
    let mut index = 0;
    while index < class.len() {
        if index + 2 < class.len() && class[index + 1] == '-' {
            found |= (class[index]..=class[index + 2]).contains(&character);
            index += 3;
        } else {
            found |= class[index] == character;
            index += 1;
        }
    }
    found != negated
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(text: &str) -> Manifest {
        basic_toml::from_str(text).unwrap()
    }

    #[test]
    fn patterns_match_whole_components() {
        assert!(matches("crates/*", "crates/a").unwrap());
        assert!(!matches("crates/*", "crates/a/b").unwrap());
        assert!(!matches("crates", "crates/a").unwrap());
        assert!(matches("crates/**", "crates/a/b").unwrap());
        assert!(matches("./member/", "member").unwrap());
        assert!(matches("a?c", "abc").unwrap());
        assert!(matches("[ab]x", "bx").unwrap());
        assert!(!matches("[!ab]x", "bx").unwrap());
        assert!(matches("[0-9]*", "7seven").unwrap());
        assert!(matches("../other", "../other").unwrap());
    }

    #[test]
    fn an_unclosed_bracket_is_refused() {
        assert!(matches("[ab", "a").is_err());
    }

    #[test]
    fn relative_paths_climb_out_of_the_workspace() {
        assert_eq!(relative("", "nested"), "nested");
        assert_eq!(relative("ws", "ws/member"), "member");
        assert_eq!(relative("ws", "other"), "../other");
        assert_eq!(relative("a/b", "c"), "../../c");
    }

    #[test]
    fn resolving_refuses_to_leave_the_checkout() {
        assert_eq!(resolve("a", "../b/./c").unwrap(), "b/c");
        assert_eq!(resolve("", "./Cargo.toml").unwrap(), "Cargo.toml");
        assert!(resolve("a", "../../x").is_err());
    }

    #[test]
    fn every_dependency_section_contributes_its_path() {
        let manifest = parsed(
            "[package]\nname = \"app\"\n\n\
             [dependencies]\nnormal = { path = \"../normal\" }\nversion = \"1\"\n\
             [dev-dependencies]\ndev = { path = \"../dev\" }\n\
             [build-dependencies]\nbuild = { path = \"../build\" }\n\
             [target.'cfg(unix)'.dependencies]\ntarget = { path = \"../target\" }\n\
             [dependencies.shared]\nworkspace = true\n\
             [dependencies.outside]\npath = \"../../../outside\"\n",
        );
        let inherited = parsed("[workspace.dependencies]\nshared = { path = \"shared\" }\n")
            .workspace
            .unwrap()
            .dependencies;
        let mut found = manifest.path_dependencies("ws/app", "ws", &inherited);
        found.sort();
        assert_eq!(
            found,
            ["ws/build", "ws/dev", "ws/normal", "ws/shared", "ws/target"]
        );
    }
}
