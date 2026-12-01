//! The places in the repository that reading the source files does not cover, and that may still
//! hold surface: UI files, `package.json` targets outside the inventory, files of another
//! language, folders skipped by name under a source folder.

use std::collections::{BTreeMap, HashSet};
use std::path::Path;

use super::Family;
use crate::lang::Lang;
use crate::ts::discover::{FileKind, Package, Workspace};

/// A place that is not covered, and the families it may hide.
pub(super) struct Gap {
    pub families: Vec<Family>,
    pub site: String,
    pub reason: String,
}

/// The folders that nothing ever reads, not even to look for gaps.
const NEVER: [&str; 3] = [".git", "node_modules", "target"];

/// The code extensions that a `package.json` target reads.
const CODE: [&str; 8] = ["js", "mjs", "cjs", "ts", "mts", "cts", "jsx", "tsx"];

/// The output folders a compiled `main` points into, and that the source replaces.
const OUTPUT_DIRS: [&str; 5] = ["dist", "build", "lib", "out", "cjs"];

fn all() -> Vec<Family> {
    Family::ALL.to_vec()
}

fn example(files: &[String]) -> String {
    let shown: Vec<&str> = files.iter().take(3).map(String::as_str).collect();
    let more = files.len().saturating_sub(shown.len());
    if more > 0 {
        format!("{}, and {more} more", shown.join(", "))
    } else {
        shown.join(", ")
    }
}

/// All the gaps of the repository `root`. `sources` are the inventoried files, `read` all those
/// the registry read (the inventory and the closure of its imports).
pub(super) fn find(
    root: &Path,
    lang: Lang,
    workspace: &Workspace,
    sources: &HashSet<String>,
    read: &HashSet<String>,
) -> Vec<Gap> {
    let mut gaps = Vec::new();
    ui_files(workspace, &mut gaps);
    if lang == Lang::Ts {
        manifest_targets(root, workspace, sources, &mut gaps);
    }
    let RepoFiles {
        files,
        dir_links,
        file_links,
    } = repo_files(root);
    other_languages(lang, &files, &mut gaps);
    skipped_dirs(lang, workspace, sources, &files, &mut gaps);
    symlinked_dirs(sources, &dir_links, &mut gaps);
    symlinked_files(lang, &file_links, read, &mut gaps);
    cython_files(lang, &files, &mut gaps);
    if lang == Lang::Python {
        importable_tests(workspace, &files, read, &mut gaps);
    }
    gaps
}

/// The configuration files (`next.config.js`, `vite.config.ts`) that discovery skips by name and
/// that nothing read, sorted. Node runs them: they may read the environment. A hidden file
/// (`.eslintrc.js`) is not walked and is not listed.
pub(super) fn config_files(lang: Lang, files: &[String], read: &HashSet<String>) -> Vec<String> {
    if lang != Lang::Ts {
        return Vec::new();
    }
    files
        .iter()
        .filter(|f| {
            let name = f.rsplit('/').next().unwrap_or(f);
            name.contains(".config.")
                && CODE.contains(&extension(f))
                && !f.ends_with(".d.ts")
                && !read.contains(*f)
                && skipped_prefix(lang, f).is_none()
        })
        .cloned()
        .collect()
}

/// The folders that are symlinks under an inventoried folder: the walk does not follow them.
fn symlinked_dirs(sources: &HashSet<String>, links: &[String], gaps: &mut Vec<Gap>) {
    let under_source = |dir: &str| match dir.rsplit_once('/') {
        Some((parent, _)) => {
            let prefix = format!("{parent}/");
            sources.iter().any(|s| s.starts_with(&prefix))
        }
        None => !sources.is_empty(),
    };
    let hidden: Vec<String> = links.iter().filter(|l| under_source(l)).cloned().collect();
    if let Some(first) = hidden.first() {
        gaps.push(Gap {
            families: all(),
            site: format!("{first}:1"),
            reason: format!(
                "{} symlinked director(y/ies) are not followed ({})",
                hidden.len(),
                example(&hidden)
            ),
        });
    }
}

/// The code files that are symlinks: discovery lists only real files, so a link is read only if
/// an import names it (the closure does follow it). Whether it points inside the repository or
/// outside it, a link that nothing read hides every family.
fn symlinked_files(lang: Lang, links: &[String], read: &HashSet<String>, gaps: &mut Vec<Gap>) {
    let unread: Vec<String> = links
        .iter()
        .filter(|l| !read.contains(*l) && skipped_prefix(lang, l).is_none())
        .filter(|l| {
            let ext = extension(l);
            CODE.contains(&ext) || Lang::ALL.iter().any(|x| x.extensions().contains(&ext))
        })
        .cloned()
        .collect();
    if let Some(first) = unread.first() {
        gaps.push(Gap {
            families: all(),
            site: format!("{first}:1"),
            reason: format!(
                "{} symlinked file(s) are not read ({})",
                unread.len(),
                example(&unread)
            ),
        });
    }
}

/// The `.pyx` files (Cython): no reader reads them.
fn cython_files(lang: Lang, files: &[String], gaps: &mut Vec<Gap>) {
    let pyx: Vec<String> = files
        .iter()
        .filter(|f| extension(f) == "pyx" && skipped_prefix(lang, f).is_none())
        .cloned()
        .collect();
    if let Some(first) = pyx.first() {
        gaps.push(Gap {
            families: all(),
            site: format!("{first}:1"),
            reason: format!(
                "{} .pyx file(s) are not read ({})",
                pyx.len(),
                example(&pyx)
            ),
        });
    }
}

/// An importable `test/` or `testing/` subpackage that discovery classes as tests: if it does not
/// look like a test suite and nothing read it, it hides surface.
fn importable_tests(
    workspace: &Workspace,
    files: &[String],
    read: &HashSet<String>,
    gaps: &mut Vec<Gap>,
) {
    let known: HashSet<&str> = workspace.files.iter().map(|f| f.path.as_str()).collect();
    let mut per: BTreeMap<String, Vec<&str>> = BTreeMap::new();
    for file in workspace.files.iter().filter(|f| f.kind == FileKind::Test) {
        let parts: Vec<&str> = file.path.split('/').collect();
        let dirs = parts.len().saturating_sub(1);
        if let Some(i) = (0..dirs).find(|&i| matches!(parts[i], "test" | "testing")) {
            per.entry(parts[..=i].join("/"))
                .or_default()
                .push(&file.path);
        }
    }
    for (dir, members) in per {
        let init = format!("{dir}/__init__.py");
        let parent = dir.rsplit_once('/').map_or("", |(p, _)| p);
        let under_root = workspace.packages.iter().any(|p| {
            !p.src_root.is_empty()
                && (parent == p.src_root || parent.starts_with(&format!("{}/", p.src_root)))
        });
        let importable = known.contains(init.as_str())
            && (under_root || known.contains(format!("{parent}/__init__.py").as_str()));
        if !importable {
            continue;
        }
        let prefix = format!("{dir}/");
        let looks_like_tests = files.iter().any(|f| {
            f.starts_with(&prefix) && {
                let name = f.rsplit('/').next().unwrap_or(f);
                (name.starts_with("test_") && name.ends_with(".py"))
                    || name.ends_with("_test.py")
                    || name == "conftest.py"
            }
        });
        let unread = members.iter().filter(|m| !read.contains(**m)).count();
        if looks_like_tests || unread == 0 {
            continue;
        }
        gaps.push(Gap {
            families: vec![Family::Export, Family::Env, Family::ErrorPath],
            site: format!("{init}:1"),
            reason: format!(
                "{dir} is importable but classified as tests; {unread} files are not read"
            ),
        });
    }
}

fn ui_files(workspace: &Workspace, gaps: &mut Vec<Gap>) {
    let ui: Vec<String> = workspace
        .files
        .iter()
        .filter(|f| f.kind == FileKind::Ui)
        .map(|f| f.path.clone())
        .collect();
    if let Some(first) = ui.first() {
        gaps.push(Gap {
            families: all(),
            site: format!("{first}:1"),
            reason: format!(
                "{} UI file(s) are not read and may export, read the environment or throw ({})",
                ui.len(),
                example(&ui)
            ),
        });
    }
}

/// The size, in bytes, of the biggest file of the repository: what sizes the computation's stack.
pub(super) fn largest_file(root: &Path) -> usize {
    let walker = crate::walk::filtered(root, |entry| {
        !(entry.file_type().is_some_and(|t| t.is_dir())
            && NEVER.contains(&entry.file_name().to_string_lossy().as_ref()))
    })
    .hidden(true)
    .require_git(false)
    .build();
    walker
        .flatten()
        .filter(|e| e.file_type().is_some_and(|t| t.is_file()))
        .filter_map(|e| e.metadata().ok())
        .map(|m| usize::try_from(m.len()).unwrap_or(usize::MAX))
        .max()
        .unwrap_or(0)
}

/// What the walk of the repository meets, relative to the root, sorted.
#[derive(Default)]
pub(super) struct RepoFiles {
    /// The real files, outside folders that nothing reads.
    pub files: Vec<String>,
    /// The folders that are symlinks: the walk does not follow them.
    pub dir_links: Vec<String>,
    /// The files that are symlinks: discovery does not list them.
    pub file_links: Vec<String>,
}

/// All the files of the repository, outside folders that nothing reads, and the symlinks.
pub(super) fn repo_files(root: &Path) -> RepoFiles {
    let walker = crate::walk::filtered(root, |entry| {
        !(entry.file_type().is_some_and(|t| t.is_dir())
            && NEVER.contains(&entry.file_name().to_string_lossy().as_ref()))
    })
    .hidden(true)
    .require_git(false)
    .build();
    let mut out = RepoFiles::default();
    // An unreadable entry (permissions, a race with a deletion) is nothing the registry can read
    // either; discovery, which makes the inventory, stops on it.
    for entry in walker.flatten() {
        // The walk starts at `root`: every entry is below it.
        let Ok(rel) = entry.path().strip_prefix(root) else {
            continue;
        };
        let rel = rel.to_string_lossy().replace('\\', "/");
        match entry.file_type() {
            Some(t) if t.is_file() => out.files.push(rel),
            Some(t) if t.is_symlink() && entry.path().is_dir() => out.dir_links.push(rel),
            Some(t) if t.is_symlink() && entry.path().is_file() => out.file_links.push(rel),
            // An ordinary folder is walked; a broken link leads to nothing that Node or Python
            // can load.
            _ => {}
        }
    }
    out.files.sort();
    out.dir_links.sort();
    out.file_links.sort();
    out
}

fn extension(path: &str) -> &str {
    path.rsplit('/')
        .next()
        .and_then(|n| n.rsplit_once('.'))
        .map_or("", |(_, e)| e)
}

/// The first folder of the path that `lang`'s discovery skips by name.
fn skipped_prefix(lang: Lang, path: &str) -> Option<String> {
    let parts: Vec<&str> = path.split('/').collect();
    let dirs = parts.len().saturating_sub(1);
    let skip = crate::lang::skip_dirs(lang);
    (0..dirs)
        .find(|&i| skip.contains(&parts[i]))
        .map(|i| parts[..=i].join("/"))
}

fn other_languages(lang: Lang, files: &[String], gaps: &mut Vec<Gap>) {
    let mut per: BTreeMap<&'static str, Vec<String>> = BTreeMap::new();
    for path in files {
        if skipped_prefix(lang, path).is_some() {
            continue;
        }
        let ext = extension(path);
        if let Some(other) = Lang::ALL
            .iter()
            .find(|l| **l != lang && l.extensions().contains(&ext))
        {
            per.entry(other.name()).or_default().push(path.clone());
        }
    }
    for (name, paths) in per {
        gaps.push(Gap {
            families: all(),
            site: format!("{}:1", paths[0]),
            reason: format!(
                "{} {name} file(s) are not read by the {} scan ({})",
                paths.len(),
                lang.name(),
                example(&paths)
            ),
        });
    }
}

fn skipped_dirs(
    lang: Lang,
    workspace: &Workspace,
    sources: &HashSet<String>,
    files: &[String],
    gaps: &mut Vec<Gap>,
) {
    let extensions = lang.extensions();
    let mut per: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for path in files {
        let Some(dir) = skipped_prefix(lang, path) else {
            continue;
        };
        if path.ends_with(".d.ts") || !extensions.contains(&extension(path)) {
            continue;
        }
        per.entry(dir).or_default().push(path.clone());
    }
    // The parent folder directly holds an inventoried file.
    let holds_source = |parent: &str| {
        sources
            .iter()
            .any(|s| s.rsplit_once('/').is_some_and(|(d, _)| d == parent))
    };
    let under_src_root = |parent: &str| {
        workspace.packages.iter().any(|p: &Package| {
            !p.src_root.is_empty()
                && (parent == p.src_root || parent.starts_with(&format!("{}/", p.src_root)))
        })
    };
    for (dir, paths) in per {
        let Some((parent, name)) = dir.rsplit_once('/') else {
            continue;
        };
        if !(holds_source(parent) || under_src_root(parent)) {
            continue;
        }
        gaps.push(Gap {
            families: all(),
            site: format!("{}:1", paths[0]),
            reason: format!(
                "`{name}` is skipped by name but sits inside the source directory `{parent}` and \
                 holds {} file(s) ({})",
                paths.len(),
                example(&paths)
            ),
        });
    }
}

/// The strings of an `exports` value, with the conditions they go through.
fn strings(value: &serde_json::Value, out: &mut Vec<String>) {
    match value {
        serde_json::Value::String(s) => out.push(s.clone()),
        serde_json::Value::Array(items) => items.iter().for_each(|v| strings(v, out)),
        serde_json::Value::Object(map) => {
            for (key, v) in map {
                // Types do not run.
                if key != "types" {
                    strings(v, out);
                }
            }
        }
        _ => {}
    }
}

/// Whether the source file the compiled `target` comes from is inventoried.
fn inventoried(target: &str, sources: &HashSet<String>) -> bool {
    if sources.contains(target) {
        return true;
    }
    let stem = target
        .rsplit_once('.')
        .map_or(target, |(stem, _)| stem)
        .to_string();
    let swapped = target.split_once('/').and_then(|(first, rest)| {
        OUTPUT_DIRS.contains(&first).then(|| {
            let rest_stem = rest.rsplit_once('.').map_or(rest, |(s, _)| s);
            format!("src/{rest_stem}")
        })
    });
    let bases = [Some(stem), swapped];
    bases.iter().flatten().any(|base| {
        CODE.iter()
            .any(|e| sources.contains(&format!("{base}.{e}")))
            || CODE
                .iter()
                .any(|e| sources.contains(&format!("{base}/index.{e}")))
    })
}

/// The targets of each `package.json` (`bin`, `main`, `module`, `exports`) that no inventoried
/// file covers.
fn manifest_targets(
    root: &Path,
    workspace: &Workspace,
    sources: &HashSet<String>,
    gaps: &mut Vec<Gap>,
) {
    for package in &workspace.packages {
        let manifest = crate::ts::discover::join(&package.dir, "package.json");
        if !crate::obligations::stays_inside(root, &manifest) {
            gaps.push(Gap {
                families: all(),
                site: format!("{manifest}:1"),
                reason: "package.json is a link that leaves the repository, so its entry points are unknown".into(),
            });
            continue;
        }
        let Ok(text) = std::fs::read_to_string(root.join(&manifest)) else {
            continue;
        };
        let Ok(json) = serde_json::from_str::<serde_json::Value>(&text) else {
            gaps.push(Gap {
                families: all(),
                site: format!("{manifest}:1"),
                reason: "package.json is not valid JSON, so its entry points are unknown".into(),
            });
            continue;
        };
        let mut targets: Vec<(&str, Vec<Family>, String)> = Vec::new();
        let bin = [
            Family::Export,
            Family::Command,
            Family::Flag,
            Family::Env,
            Family::ErrorPath,
        ];
        let main = [
            Family::Export,
            Family::Route,
            Family::Env,
            Family::ErrorPath,
        ];
        for (field, families) in [
            ("bin", bin.to_vec()),
            ("main", main.to_vec()),
            ("module", main.to_vec()),
            ("exports", main.to_vec()),
        ] {
            let Some(value) = json.get(field) else {
                continue;
            };
            let mut found = Vec::new();
            strings(value, &mut found);
            for target in found {
                targets.push((field, families.clone(), target));
            }
        }
        for (field, families, target) in targets {
            let relative = target.trim_start_matches("./");
            if relative.contains('*') {
                gaps.push(Gap {
                    families,
                    site: format!("{manifest}:1"),
                    reason: format!(
                        "`{field}` target `{target}` is a pattern: the files it covers are not listed"
                    ),
                });
                continue;
            }
            let ext = extension(relative);
            let code = CODE.contains(&ext) || (field == "bin" && ext.is_empty());
            if !code || relative.ends_with(".d.ts") {
                continue;
            }
            let path = crate::ts::discover::join(&package.dir, relative);
            if !inventoried(&path, sources) {
                gaps.push(Gap {
                    families,
                    site: format!("{manifest}:1"),
                    reason: format!(
                        "`{field}` points at `{path}`, which no inventoried source file backs"
                    ),
                });
            }
        }
    }
}

/// Whether the repository declares a command in a `package.json` (`bin`).
pub(super) fn declares_bin(root: &Path, workspace: &Workspace) -> bool {
    workspace.packages.iter().any(|package| {
        let manifest = crate::ts::discover::join(&package.dir, "package.json");
        crate::obligations::read_inside(root, &manifest)
            .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
            .is_some_and(|j| j.get("bin").is_some_and(|b| !b.is_null()))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(paths: &[&str]) -> HashSet<String> {
        paths.iter().map(|p| (*p).to_string()).collect()
    }

    #[test]
    fn a_compiled_target_is_backed_by_its_source() {
        let sources = set(&["src/cli.ts", "src/lib/index.ts"]);
        assert!(inventoried("dist/cli.js", &sources));
        assert!(inventoried("dist/lib/index.js", &sources));
        assert!(inventoried("dist/lib", &sources));
        assert!(!inventoried("dist/other.js", &sources));
        assert!(inventoried("src/cli.ts", &sources));
    }

    #[test]
    fn config_files_are_the_unread_code_files_named_like_one() {
        let files: Vec<String> = [
            "next.config.js",
            "src/app.config.ts",
            "src/build/x.config.js",
            "src/config.ts",
            "types/a.config.d.ts",
            "vite.config.json",
            "web/vite.config.mts",
        ]
        .iter()
        .map(|f| (*f).to_string())
        .collect();
        let read = set(&["src/app.config.ts"]);
        assert_eq!(
            config_files(Lang::Ts, &files, &read),
            ["next.config.js", "web/vite.config.mts"]
        );
        assert!(config_files(Lang::Python, &files, &read).is_empty());
    }

    #[test]
    fn the_first_skipped_folder_of_a_path_is_found() {
        assert_eq!(
            skipped_prefix(Lang::Ts, "src/build/a.ts").as_deref(),
            Some("src/build")
        );
        assert_eq!(skipped_prefix(Lang::Ts, "src/a.ts"), None);
    }
}
