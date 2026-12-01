//! La fermeture des imports: les fichiers que la découverte écarte (`database.config.ts`, un
//! sous-paquet `testing`) mais qu'un fichier inventorié importe par un spécificateur littéral.
//! Le registre les lit comme les autres; un fichier que rien n'importe reste hors registre.
//!
//! Un import qui ne se suit pas et qui pourrait pourtant désigner du code du dépôt (un alias qui
//! ne se résout pas, un paquet que personne ne déclare) devient un site: le registre ne conclut
//! pas qu'il n'y a rien derrière.

use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;

use super::facts::normalize;
use super::python_modules;
use super::ts_file;
use crate::lang::Lang;
use crate::ts::tsconfig::PathAliases;

/// Les dossiers qu'aucune lecture n'ouvre.
const NEVER: [&str; 3] = [".git", "node_modules", "target"];

/// Les extensions de code qu'une fermeture TS lit (l'interface et les types seuls n'en sont pas).
const TS_SOURCES: [&str; 6] = ["ts", "mts", "cts", "js", "mjs", "cjs"];

/// Les extensions d'un fichier que Node charge comme du code natif: aucun lecteur ne l'ouvre.
const NATIVE: [&str; 2] = ["node", "wasm"];

/// Ce que devient un import.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Followed {
    /// Un fichier du dépôt, à lire.
    File(String),
    /// Rien à lire: module intégré, paquet déclaré, fichier de données (JSON, CSS...) ou import
    /// de types seuls.
    Ignored,
    /// Du code du dépôt peut se cacher derrière; la raison du site.
    Unfollowed(String),
}

/// Ce qu'il faut savoir du dépôt pour suivre un import.
pub(super) struct Resolver<'a> {
    pub root: &'a Path,
    pub lang: Lang,
    /// Les racines où un import absolu Python se cherche.
    pub bases: &'a [String],
    /// Les noms de paquets que les `package.json` du dépôt déclarent ou sont.
    pub declared: &'a HashSet<String>,
    /// Les noms des paquets du dépôt lui-même (les `package.json` du workspace).
    pub workspace: &'a HashSet<String>,
    /// Au moins un `package.json` du dépôt déclare une dépendance.
    pub has_dependencies: bool,
    /// Les alias du `tsconfig.json` le plus proche, par dossier.
    pub aliases: RefCell<HashMap<String, PathAliases>>,
}

impl Resolver<'_> {
    /// Suit `spec`, importé depuis `from`. `type_only`: l'import ne laisse aucune trace à
    /// l'exécution; il se lit s'il se résout mais n'est jamais un site.
    pub fn follow(&self, from: &str, spec: &str, type_only: bool) -> Followed {
        match self.lang {
            Lang::Ts => self.follow_ts(from, spec, type_only),
            Lang::Python => self.follow_python(from, spec, type_only),
            // La fermeture ne suit que TS et Python: les autres langages n'ont pas de lecteur
            // d'imports (`Reader::imports` ne rend rien pour eux).
            _ => Followed::Ignored,
        }
    }

    /// Le paquet `package`, importé depuis `from` par l'un des spécificateurs `specs` (ceux du
    /// fichier qui le nomment; le nom seul à défaut), est du code du dépôt: un paquet du
    /// workspace, un alias `tsconfig` qui mène à un fichier lu, un module ou un paquet Python
    /// présent sous les racines de recherche. Les règles sont celles de `follow`: le dépôt se
    /// reconnaît comme la fermeture le reconnaît.
    pub fn owns(&self, from: &str, package: &str, specs: &[&str]) -> bool {
        let tried: Vec<&str> = if specs.is_empty() {
            vec![package]
        } else {
            specs.to_vec()
        };
        match self.lang {
            Lang::Ts => {
                self.workspace.contains(package)
                    || tried
                        .iter()
                        .any(|spec| matches!(self.follow(from, spec, false), Followed::File(_)))
            }
            Lang::Python => tried.iter().any(|spec| {
                matches!(self.follow(from, spec, false), Followed::File(_))
                    || self.namespace_package(from, spec)
            }),
            _ => false,
        }
    }

    /// Un dossier du dépôt sans `__init__.py` porte le module de plus haut niveau de `spec`:
    /// un paquet d'espace de noms (PEP 420).
    fn namespace_package(&self, from: &str, spec: &str) -> bool {
        let top = spec.split('.').next().unwrap_or(spec);
        if top.is_empty() {
            return false;
        }
        let beside = from.rsplit_once('/').map_or("", |(d, _)| d).to_string();
        self.bases
            .iter()
            .chain(std::iter::once(&beside))
            .map(|base| {
                if base.is_empty() {
                    top.to_string()
                } else {
                    format!("{base}/{top}")
                }
            })
            .any(|dir| !skipped(self.lang, &format!("{dir}/x")) && self.root.join(dir).is_dir())
    }

    fn follow_python(&self, from: &str, spec: &str, type_only: bool) -> Followed {
        let candidates = python_modules(from, spec, self.bases);
        if let Some(file) = self.first_readable(candidates.clone()) {
            return Followed::File(file);
        }
        if type_only {
            return Followed::Ignored;
        }
        if let Some(hidden) = self.unread_code(&candidates) {
            return not_read(spec, &hidden);
        }
        // Un import absolu sans fichier sous les racines de recherche est un paquet installé;
        // le détecteur de surface le classe (`Surface::unknown_packages`).
        if !spec.starts_with('.') {
            return Followed::Ignored;
        }
        // Un import relatif désigne le dépôt. Sans fichier `.py`, il reste le dossier d'un paquet
        // d'espace de noms (ses modules sont dans l'inventaire, ou le dossier est écarté), ou
        // rien de lisible: un module compilé (`.so`, `.pyd`), généré à la construction, ou un
        // import cassé. Rien ne prouve alors qu'il n'y a pas de surface derrière.
        let folder = candidates
            .iter()
            .filter_map(|c| c.strip_suffix("__init__.py"))
            .map(|d| d.trim_end_matches('/'))
            .find(|d| self.root.join(d).is_dir());
        match folder {
            Some(dir) if skipped(self.lang, &format!("{dir}/x")) => not_read(spec, dir),
            Some(_) => Followed::Ignored,
            None => Followed::Unfollowed(format!(
                "import \"{spec}\" is not followed: no file of the repository backs it \
                 (a compiled or generated module?)"
            )),
        }
    }

    fn follow_ts(&self, from: &str, spec: &str, type_only: bool) -> Followed {
        if spec.starts_with("./") || spec.starts_with("../") {
            let candidates = ts_file::candidates(from, spec);
            if let Some(file) = self.first_readable(candidates.clone()) {
                return Followed::File(file);
            }
            if type_only {
                return Followed::Ignored;
            }
            if let Some(hidden) = self.unread_code(&candidates) {
                return not_read(spec, &hidden);
            }
            // Un fichier présent qui n'est pas du code (JSON, CSS, texte) est une donnée: le code
            // qui la lit est lu, lui. Un fichier de déclarations seul (`x.d.ts`) ne porte que des
            // types, que la compilation efface avec l'import.
            let declarations = |c: &String| {
                c.strip_suffix(".ts")
                    .filter(|stem| !stem.ends_with(".d"))
                    .is_some_and(|stem| self.root.join(format!("{stem}.d.ts")).is_file())
            };
            if candidates
                .iter()
                .any(|c| self.root.join(c).is_file() || declarations(c))
            {
                return Followed::Ignored;
            }
            // Aucun fichier: un module généré à la construction, ou un import cassé. On ne peut
            // pas prouver qu'il n'y a rien derrière.
            return Followed::Unfollowed(format!(
                "import \"{spec}\" is not followed: no file of the repository backs it \
                 (a generated file?)"
            ));
        }
        if crate::ts::scan::platform_of(spec).is_some() {
            return Followed::Ignored;
        }
        if let Some(found) = self.alias(from, spec) {
            return match found {
                Some(file) => Followed::File(file),
                None if type_only => Followed::Ignored,
                None => unfollowed(spec),
            };
        }
        if type_only || self.declared.contains(crate::ts::deps::package_name(spec)) {
            return Followed::Ignored;
        }
        // Un alias de bundler s'écrit comme un paquet; seuls ceux qui s'écrivent d'une façon que
        // aucun paquet n'a (`#x`, `~/x`, `@/x`) se reconnaissent sans le manifeste. Un dépôt dont
        // aucun manifeste ne déclare une dépendance ne dit rien des paquets: un nom nu y est
        // ignoré plutôt que de faire un site de chaque import (`commander`, `express`...). Les
        // familles de surface n'y perdent rien: un paquet que le détecteur ne connaît pas y fait
        // un site par `Surface::unknown_packages`. Ce qui reste non prouvé: un alias de bundler
        // vers du code du dépôt qui n'est pas dans l'inventaire (dossier écarté), pour les
        // exports et les chemins d'erreur.
        let alias_shaped = spec.starts_with(['#', '~']) || spec.starts_with("@/");
        if alias_shaped || self.has_dependencies {
            return unfollowed(spec);
        }
        Followed::Ignored
    }

    /// `None`: `spec` n'est pas un alias du `tsconfig.json` le plus proche. `Some(fichier)`: un
    /// alias, et le fichier lisible qu'il désigne s'il y en a un.
    fn alias(&self, from: &str, spec: &str) -> Option<Option<String>> {
        let dir = from.rsplit_once('/').map_or("", |(d, _)| d);
        let bases = self
            .aliases
            .borrow_mut()
            .entry(dir.to_string())
            .or_insert_with(|| PathAliases::nearest(self.root, dir))
            .candidates(spec);
        if bases.is_empty() {
            return None;
        }
        Some(
            bases
                .iter()
                .filter_map(|b| normalize(b))
                .find_map(|b| self.first_readable(ts_file::expand(&b))),
        )
    }

    fn first_readable(&self, candidates: Vec<String>) -> Option<String> {
        candidates
            .into_iter()
            .find(|c| readable(self.root, self.lang, c))
    }

    /// Le premier candidat présent qui est du code sans être lisible par la fermeture: rangé
    /// dans un dossier qu'aucune lecture n'ouvre, ou d'une forme qu'elle ne lit pas (`.tsx`,
    /// `.jsx`, module natif `.node`).
    fn unread_code(&self, candidates: &[String]) -> Option<String> {
        candidates
            .iter()
            .find(|c| {
                let name = c.rsplit('/').next().unwrap_or("");
                let ext = name.rsplit_once('.').map_or("", |(_, e)| e);
                let code = match self.lang {
                    Lang::Ts => {
                        (TS_SOURCES.contains(&ext)
                            || crate::ts::discover::UI_EXTS.contains(&ext)
                            || NATIVE.contains(&ext))
                            && !name.contains(".d.")
                    }
                    Lang::Python => ext == "py",
                    _ => false,
                };
                code && !readable(self.root, self.lang, c) && self.root.join(c.as_str()).is_file()
            })
            .cloned()
    }
}

fn not_read(spec: &str, file: &str) -> Followed {
    Followed::Unfollowed(format!(
        "import \"{spec}\" is not followed: it loads {file}, which the scan does not read"
    ))
}

fn unfollowed(spec: &str) -> Followed {
    Followed::Unfollowed(format!(
        "import \"{spec}\" is not followed: it is neither a relative path, a resolved alias nor \
         a declared package"
    ))
}

/// Les dossiers dont un import absolu Python nomme un paquet du dépôt: le parent de chaque paquet
/// de plus haut niveau (un dossier à `__init__.py` dont le parent n'en a pas).
pub(super) fn package_roots(lang: Lang, files: &[String]) -> BTreeSet<String> {
    let with_init: HashSet<&str> = files
        .iter()
        .filter_map(|f| f.strip_suffix("/__init__.py"))
        .collect();
    with_init
        .iter()
        .filter(|dir| !skipped(lang, &format!("{dir}/__init__.py")))
        .filter_map(|dir| {
            let parent = dir.rsplit_once('/').map_or("", |(p, _)| p);
            (!with_init.contains(parent)).then(|| parent.to_string())
        })
        .collect()
}

/// Le chemin passe par un dossier que la lecture n'ouvre pas.
fn skipped(lang: Lang, path: &str) -> bool {
    let parts: Vec<&str> = path.split('/').collect();
    let dirs = parts.len().saturating_sub(1);
    let skip = crate::lang::skip_dirs(lang);
    parts[..dirs]
        .iter()
        .any(|p| skip.contains(p) || NEVER.contains(p))
}

/// Un vrai fichier du bon langage, hors des dossiers ignorés.
fn readable(root: &Path, lang: Lang, path: &str) -> bool {
    if skipped(lang, path) {
        return false;
    }
    let name = path.rsplit('/').next().unwrap_or("");
    let ext = name.rsplit_once('.').map_or("", |(_, e)| e);
    let right_kind = match lang {
        Lang::Ts => TS_SOURCES.contains(&ext) && !name.contains(".d."),
        Lang::Python => ext == "py",
        _ => false,
    };
    right_kind && root.join(path).is_file()
}
