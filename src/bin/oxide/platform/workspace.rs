//! The workspace Cargo selects for a package, decided from the manifests in the
//! uploaded tree. The machine runs Cargo on that tree, so the decision reads
//! what the upload holds: an ignored manifest is not uploaded, and no local
//! Cargo runs, so the requested toolchain never has to be installed or parse
//! the manifest.
//!
//! The rule follows Cargo's: an explicit `package.workspace` names the root; a
//! package that is itself a workspace is its own root; otherwise the nearest
//! ancestor with a `[workspace]` table takes the package as a member, or
//! excludes it, and a package neither listed nor excluded is refused.

use super::source;
use serde::Deserialize;

#[derive(Deserialize)]
struct Manifest {
    package: Option<Package>,
    workspace: Option<Workspace>,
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
        return match standing(&root, &package, &workspace)? {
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
        return match standing(&ancestor, &package, &workspace)? {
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
fn standing(root: &str, dir: &str, workspace: &Workspace) -> Result<Standing, String> {
    if root == dir {
        return Ok(Standing::Member);
    }
    let relative = relative(root, dir);
    for pattern in &workspace.exclude {
        if matches(pattern, &relative)? {
            return Ok(Standing::Excluded);
        }
    }
    for pattern in &workspace.members {
        if matches(pattern, &relative)? {
            return Ok(Standing::Member);
        }
    }
    Ok(Standing::Neither)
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
    let mut parts = components(dir);
    for part in relative.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if parts.pop().is_none() {
                    return Err(format!("{relative} leaves the checkout"));
                }
            }
            name => parts.push(name),
        }
    }
    Ok(parts.join("/"))
}

fn components(path: &str) -> Vec<&str> {
    path.split('/').filter(|part| !part.is_empty()).collect()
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
    within(&pattern, &name)
}

fn within(pattern: &[char], name: &[char]) -> Result<bool, String> {
    match pattern.first() {
        None => Ok(name.is_empty()),
        Some('*') => {
            for skip in 0..=name.len() {
                if within(&pattern[1..], &name[skip..])? {
                    return Ok(true);
                }
            }
            Ok(false)
        }
        Some('?') => Ok(!name.is_empty() && within(&pattern[1..], &name[1..])?),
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
            Ok(accepted && within(&pattern[close + 1..], &name[1..])?)
        }
        Some(character) => {
            Ok(name.first() == Some(character) && within(&pattern[1..], &name[1..])?)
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
}
