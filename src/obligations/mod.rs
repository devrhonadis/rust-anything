//! Le registre d'obligations: l'inventaire statique de ce que l'original offre (exports, commandes,
//! drapeaux, routes, variables d'environnement, chemins d'erreur), lu dans le code source et non
//! dans les enregistrements. Une fonctionnalité que personne n'a enregistrée y figure quand même.
//!
//! Le registre échoue du côté sûr. Tout ce qui peut être nommé est une obligation; ce qui existe
//! sans pouvoir être nommé est un site non énuméré, et une famille qui en compte reste ouverte
//! (`partial` ou `unknown`).
//!
//! Le registre ne certifie pas ce qu'il ne peut pas prouver. Seule la famille `export` peut être
//! `complete`: ses éléments se lisent en entier dans la syntaxe. Les commandes, les drapeaux, les
//! routes et les variables d'environnement se déclarent de façons que nul détecteur ne connaît
//! toutes; ces familles sont au mieux `enumerated` (ce que les détecteurs reconnaissent est
//! listé, rien d'inconnu n'a été vu) ou `none-found`, et c'est une personne qui atteste qu'il
//! n'y a rien d'autre.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fmt::Write as _;
use std::path::Path;
use std::sync::LazyLock;

use anyhow::{Context, Result};
use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::lang::Lang;
use crate::ts::discover::{FileKind, Workspace};
use crate::walk::Canonical;

mod closure;
pub mod evidence;
mod facts;
mod gaps;
mod py_file;
mod python;
pub mod standing;
pub mod surface;
mod ts;
mod ts_file;

use facts::FileFacts;
use surface::{Found, Surface};

/// Version du format du registre.
pub const SCHEMA: &str = "rust-anything/obligations@1";
/// Où `--write` range le registre, depuis la racine du dépôt.
pub const LEDGER_FILE: &str = "rust/OBLIGATIONS.json";

/// Longueur maximale, en caractères, de la partie « instruction » d'un identifiant d'erreur.
const SLUG_LENGTH: usize = 60;
/// Nombre de sites non énumérés montrés dans le texte; le JSON les liste tous.
const SHOWN_UNRESOLVED: usize = 50;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Family {
    Export,
    Command,
    Flag,
    Route,
    Env,
    ErrorPath,
}

impl Family {
    /// Les familles dans l'ordre du registre.
    pub const ALL: [Self; 6] = [
        Self::Export,
        Self::Command,
        Self::Flag,
        Self::Route,
        Self::Env,
        Self::ErrorPath,
    ];

    /// Le nom écrit dans le JSON et dans le texte.
    pub fn label(self) -> &'static str {
        match self {
            Self::Export => "export",
            Self::Command => "command",
            Self::Flag => "flag",
            Self::Route => "route",
            Self::Env => "env",
            Self::ErrorPath => "error-path",
        }
    }

    /// Le nom employé dans une phrase.
    fn noun(self) -> &'static str {
        match self {
            Self::Export => "export",
            Self::Command => "command",
            Self::Flag => "flag",
            Self::Route => "route",
            Self::Env => "environment variable",
            Self::ErrorPath => "error path",
        }
    }
}

impl std::str::FromStr for Family {
    type Err = String;

    /// Lit le nom écrit par `label`; l'erreur liste les noms valables.
    fn from_str(s: &str) -> Result<Self, String> {
        Self::ALL
            .into_iter()
            .find(|f| f.label() == s)
            .ok_or_else(|| {
                let names: Vec<&str> = Self::ALL.iter().map(|f| f.label()).collect();
                format!("unknown family `{s}` (one of {})", names.join(", "))
            })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Completeness {
    /// Tout ce que la famille contient est listé, preuve à l'appui: une lecture complète de la
    /// syntaxe. Seule la famille `export` peut l'être.
    Complete,
    /// Ce que les détecteurs reconnaissent est listé et ils n'ont rien vu qu'ils ne sachent
    /// nommer. Ce n'est pas une preuve: une forme qu'ils ne connaissent pas reste invisible, et
    /// une personne atteste la famille.
    Enumerated,
    /// Une partie est listée, des sites n'ont pas pu l'être.
    Partial,
    /// On ne sait pas ce que la famille contient.
    Unknown,
    /// Les détecteurs n'ont rien trouvé et rien ne signale cette surface. Pas une preuve non
    /// plus: une personne atteste que l'application n'en a pas.
    NoneFound,
}

impl std::str::FromStr for Completeness {
    type Err = String;

    /// Lit le nom écrit par `label`; l'erreur liste les noms valables.
    fn from_str(s: &str) -> Result<Self, String> {
        [
            Self::Complete,
            Self::Enumerated,
            Self::Partial,
            Self::Unknown,
            Self::NoneFound,
        ]
        .into_iter()
        .find(|c| c.label() == s)
        .ok_or_else(|| {
            format!(
                "unknown state `{s}` (one of complete, enumerated, partial, unknown, none-found)"
            )
        })
    }
}

impl Completeness {
    pub fn label(self) -> &'static str {
        match self {
            Self::Complete => "complete",
            Self::Enumerated => "enumerated",
            Self::Partial => "partial",
            Self::Unknown => "unknown",
            Self::NoneFound => "none-found",
        }
    }

    /// Le registre sait que la famille contient des éléments qu'il ne liste pas.
    pub fn is_open(self) -> bool {
        matches!(self, Self::Partial | Self::Unknown)
    }

    /// Rien d'inconnu n'a été vu, mais rien ne le prouve: il faut l'attestation d'une personne.
    pub fn needs_attestation(self) -> bool {
        matches!(self, Self::Enumerated | Self::NoneFound)
    }
}

/// Le détail d'un drapeau qui est un argument positionnel.
pub const POSITIONAL: &str = "positional";
/// Le détail d'un positionnel qui peut avaler les options écrites après lui (`argparse.REMAINDER`,
/// `"..."`, `argparse.PARSER`, ou un `nargs` que le détecteur ne sait pas lire).
pub const POSITIONAL_REMAINDER: &str = "positional remainder";
/// Le segment de détail d'une option qui prend le reste de la ligne (`nargs=argparse.REMAINDER`,
/// `"..."`, `PARSER`, ou un `nargs` que le détecteur ne sait pas lire): les options écrites après
/// elle lui appartiennent peut-être. Il suit les alias, séparé par `; `.
pub const OPTION_REMAINDER: &str = "takes the rest of the line";

/// Une chose que l'original offre et qu'un port doit reprendre ou écarter en connaissance de cause.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Obligation {
    /// Stable d'une exécution à l'autre: ne contient aucun numéro de ligne.
    pub id: String,
    pub family: Family,
    pub name: String,
    /// `chemin/depuis/la/racine.ts:12`, relatif au dépôt, séparateurs `/`.
    pub site: String,
    /// L'unité d'`analyze` qui contient le fichier, quand il y en a une.
    pub unit: Option<String>,
    /// Alias d'un drapeau, gestionnaire d'une route, instruction qui lève une erreur...
    pub detail: Option<String>,
}

impl Obligation {
    /// Un argument positionnel, avalant ou non les options qui le suivent.
    pub fn is_positional(&self) -> bool {
        matches!(
            self.detail.as_deref(),
            Some(POSITIONAL | POSITIONAL_REMAINDER)
        )
    }

    /// Un positionnel qui peut avaler les options écrites après lui.
    pub fn is_remainder(&self) -> bool {
        self.detail.as_deref() == Some(POSITIONAL_REMAINDER)
    }

    /// Une option qui peut avaler les options écrites après elle (voir `OPTION_REMAINDER`).
    pub fn is_remainder_option(&self) -> bool {
        self.detail
            .as_deref()
            .is_some_and(|d| d.split("; ").any(|s| s.trim() == OPTION_REMAINDER))
    }
}

/// Un endroit où la surface existe sans avoir pu être énumérée.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Unresolved {
    pub family: Family,
    pub site: String,
    pub reason: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FamilyReport {
    pub family: Family,
    pub completeness: Completeness,
    pub count: usize,
    pub reason: Option<String>,
    /// Les détecteurs qui ont lu cette famille: ce qui a produit son énumération.
    #[serde(default)]
    pub detectors: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ledger {
    pub schema: String,
    pub language: Lang,
    /// `cli`, `server` ou `library`, comme `analyze --whole-app`.
    pub shape: String,
    pub families: Vec<FamilyReport>,
    pub obligations: Vec<Obligation>,
    pub unresolved: Vec<Unresolved>,
}

/// Une obligation avec sa place dans les sources, pour la trier et la dédoubler.
struct Draft {
    file: String,
    line: u32,
    obligation: Obligation,
}

/// Un site non énuméré, avec sa place en nombres pour le trier dans l'ordre des lignes.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Site {
    family: Family,
    file: String,
    line: u32,
    reason: String,
}

impl Site {
    fn into_unresolved(self) -> Unresolved {
        Unresolved {
            family: self.family,
            site: format!("{}:{}", self.file, self.line),
            reason: self.reason,
        }
    }
}

/// Ce que la lecture des fichiers a rassemblé.
#[derive(Default)]
struct Inventory {
    exports: Vec<Draft>,
    errors: Vec<Draft>,
    /// Les fonctions dont on cherche les chemins d'erreur par lecture de lignes (langages sans
    /// lecture de l'arbre): (nom, fichier, ligne).
    raisers: Vec<(String, String, u32)>,
    surface: Vec<Draft>,
    sites: Vec<Site>,
    /// Les ré-exports relatifs sans renommage: (fichier, ligne, spécificateur).
    reexports: Vec<(String, u32, String)>,
    recognised: BTreeSet<(Family, String)>,
    /// Les paquets que le détecteur du dernier fichier lu ne sait pas classer: (paquet, ligne).
    /// La fermeture les reprend aussitôt, avec les imports du fichier.
    pending_packages: Vec<(String, u32)>,
}

/// La raison d'un site de paquet inconnu, après `package <nom> `.
const UNKNOWN_PACKAGE: &str = "is not one rust-anything knows: it may declare commands, flags or \
                               routes, or read the environment";

/// Les familles qu'un paquet inconnu peut déclarer ou lire.
const SURFACE_FAMILIES: [Family; 4] = [Family::Command, Family::Flag, Family::Route, Family::Env];

/// La raison du site d'un paquet inconnu importé par `files` fichiers.
fn unknown_package_reason(package: &str, files: usize) -> String {
    if files > 1 {
        format!("package {package} {UNKNOWN_PACKAGE} (imported by {files} files)")
    } else {
        format!("package {package} {UNKNOWN_PACKAGE}")
    }
}

/// Le nom de paquet d'un spécificateur, comme les détecteurs le normalisent (`@scope/pkg` ou
/// `pkg` en TS, module de plus haut niveau en Python); `None` pour un import relatif.
fn package_of(lang: Lang, spec: &str) -> Option<&str> {
    match lang {
        Lang::Ts if !(spec.starts_with("./") || spec.starts_with("../")) => {
            Some(crate::ts::deps::package_name(spec))
        }
        Lang::Python if !spec.starts_with('.') => spec.split('.').next(),
        _ => None,
    }
}

/// Le détecteur de surface d'un fichier: `(chemin, texte)`.
pub type Detector<'a> = &'a dyn Fn(&str, &str) -> Surface;

/// Le registre d'obligations du dépôt `root`. `lang` force le langage; sinon il est détecté.
pub fn ledger(root: &Path, lang: Option<Lang>) -> Result<Ledger> {
    build(root, lang, None)
}

/// Comme `ledger`, avec un détecteur de surface fourni (pour les tests): il lit chaque fichier
/// source, quel que soit le langage.
pub fn ledger_with(root: &Path, lang: Option<Lang>, detector: Detector) -> Result<Ledger> {
    build(root, lang, Some(detector))
}

fn build(root: &Path, lang: Option<Lang>, injected: Option<Detector>) -> Result<Ledger> {
    let root = root
        .canonical()
        .with_context(|| format!("listing the obligations of {}", root.display()))?;
    // `analyze` descend récursivement dans les fichiers: sur le fil appelant, un fichier de dizaines
    // de milliers de maillons fait déborder la pile. Le calcul de l'analyse tourne donc sur un fil
    // dont la pile suit le plus gros fichier du dépôt; rien n'est écrit avant la fin.
    let biggest = gaps::largest_file(&root);
    let (report, app) = facts::on_stack_of(biggest, &|| {
        let report = match lang {
            Some(lang) => crate::analyze::analyze_lang(&root, lang),
            None => crate::analyze::analyze(&root),
        }?;
        let app = crate::whole_app::whole_app(&root, &report);
        Ok::<_, anyhow::Error>((report, app))
    })?;
    let lang = report.language;
    let units: HashMap<&str, &str> = report
        .units
        .iter()
        .flat_map(|u| u.files.iter().map(|f| (f.as_str(), u.id.as_str())))
        .collect();

    crate::profile::use_project_types(&root, lang);
    let workspace = discover(&root, lang)?;
    let mut sources: Vec<String> = workspace
        .files
        .iter()
        .filter(|f| f.kind == FileKind::Source)
        .map(|f| f.path.clone())
        .collect();
    sources.sort_unstable();
    sources.dedup();
    let inventoried: HashSet<String> = sources.iter().cloned().collect();
    let mut known: HashSet<String> = workspace.files.iter().map(|f| f.path.clone()).collect();

    let default: Option<Detector> = match lang {
        Lang::Ts => Some(&ts::surface),
        Lang::Python => Some(&python::surface),
        _ => None,
    };
    let detector = injected.or(default);

    // Les noms de paquets du dépôt: un dossier qui contient un `__init__.py`.
    let own: HashSet<String> = known
        .iter()
        .filter_map(|p| p.strip_suffix("/__init__.py"))
        .filter_map(|dir| dir.rsplit('/').next())
        .map(str::to_string)
        .collect();
    let repo = gaps::repo_files(&root).files;
    let bases: Vec<String> = std::iter::once(String::new())
        .chain(workspace.packages.iter().map(|p| p.src_root.clone()))
        .chain(closure::package_roots(lang, &repo))
        .collect::<BTreeSet<String>>()
        .into_iter()
        .collect();
    let declared: HashSet<String> = workspace
        .packages
        .iter()
        .flat_map(|p| {
            std::iter::once(p.name.clone())
                .chain(p.deps.iter().cloned())
                .chain(p.dev_deps.iter().cloned())
        })
        .collect();
    let own_packages: HashSet<String> = workspace.packages.iter().map(|p| p.name.clone()).collect();
    let resolver = closure::Resolver {
        root: &root,
        lang,
        bases: &bases,
        declared: &declared,
        workspace: &own_packages,
        has_dependencies: workspace
            .packages
            .iter()
            .any(|p| !p.deps.is_empty() || !p.dev_deps.is_empty()),
        aliases: std::cell::RefCell::new(HashMap::new()),
    };

    // Python: les scripts et commandes que les manifestes déclarent, et les scripts à shebang.
    let entries = if lang == Lang::Python {
        python::manifest::entries(&root, &workspace, &repo, &app.entry_points)
    } else {
        python::manifest::Entries::default()
    };

    let mut inventory = Inventory::default();
    let reader = Reader {
        root: &root,
        real_root: root.canonicalize().ok(),
        lang,
        detector,
        own: &own,
    };
    // L'inventaire de la découverte, puis la fermeture de ses imports littéraux: un fichier que
    // la découverte écarte (`*.config.ts`, un sous-paquet `testing`) mais qu'un fichier lu importe
    // est lu aussi.
    let mut read: HashSet<String> = inventoried.clone();
    let mut queue: VecDeque<(String, Depth)> =
        sources.iter().map(|s| (s.clone(), Depth::Whole)).collect();
    let mut configs_queued = false;
    // Les paquets externes inconnus des détecteurs, (paquet, fichier, ligne), et les paquets dont
    // un import est déjà un site « is not followed ».
    let mut foreign: Vec<(String, String, u32)> = Vec::new();
    let mut unfollowed: HashSet<String> = HashSet::new();
    loop {
        let Some((path, depth)) = queue.pop_front() else {
            // Les fichiers de configuration que la découverte écarte par leur nom et que la
            // fermeture n'a pas atteints: ils s'exécutent pourtant (`next.config.js`), donc les
            // détecteurs de surface les lisent, une fois la fermeture de l'inventaire finie.
            if configs_queued {
                break;
            }
            configs_queued = true;
            for config in gaps::config_files(lang, &repo, &read) {
                read.insert(config.clone());
                queue.push_back((config, Depth::Surface));
            }
            for script in &entries.files {
                if read.insert(script.clone()) {
                    queue.push_back((script.clone(), Depth::Surface));
                }
            }
            continue;
        };
        let unit = units.get(path.as_str()).copied();
        let imports = reader.read(&mut inventory, &path, unit, depth);
        for (package, line) in std::mem::take(&mut inventory.pending_packages) {
            let specs: Vec<&str> = imports
                .iter()
                .map(|i| i.specifier.as_str())
                .filter(|s| package_of(lang, s) == Some(package.as_str()))
                .collect();
            // Un paquet que la fermeture fait déjà un site reste ici: `unknown_packages` l'écarte
            // une fois tous les sites « is not followed » connus.
            if !resolver.owns(&path, &package, &specs) {
                foreign.push((package, path.clone(), line));
            }
        }
        for import in imports {
            match resolver.follow(&path, &import.specifier, import.type_only) {
                closure::Followed::File(target) => {
                    if read.insert(target.clone()) {
                        known.insert(target.clone());
                        queue.push_back((target, Depth::Whole));
                    }
                }
                closure::Followed::Ignored => {}
                closure::Followed::Unfollowed(reason) => {
                    if let Some(package) = package_of(lang, &import.specifier) {
                        unfollowed.insert(package.to_string());
                    }
                    inventory.site_at(depth, &path, import.line, &reason);
                }
            }
        }
    }
    inventory.unknown_packages(foreign, &unfollowed);
    inventory.resolve_reexports(lang, &known, &bases);
    inventory.add_gaps(gaps::find(&root, lang, &workspace, &inventoried, &read));
    inventory.add_gaps(entries.gaps);
    inventory.scan_lines(lang, &root, &units);

    let has_cli = app.entry_points.iter().any(|e| e.kind == "cli")
        || (lang == Lang::Ts && gaps::declares_bin(&root, &workspace))
        || entries.cli;
    let has_server = app.entry_points.iter().any(|e| e.kind == "server");
    let context = App {
        lang,
        shape: app.shape.to_string(),
        reader: detector.map(|_| surface_reader(lang)),
        has_cli,
        has_server,
    };
    Ok(assemble(inventory, &context))
}

/// Le nom du lecteur qui a parcouru les fichiers pour les familles de surface.
fn surface_reader(lang: Lang) -> String {
    match lang {
        Lang::Ts => "oxc-surface".to_string(),
        Lang::Python => "tree-sitter-surface".to_string(),
        other => format!("{}-surface", other.name().to_lowercase()),
    }
}

fn discover(root: &Path, lang: Lang) -> Result<Workspace> {
    match lang {
        Lang::Ts => crate::ts::discover::discover(root),
        _ => crate::lang::discover(lang, root),
    }
}

/// Ce qu'on sait de l'application quand on décide si ses familles sont complètes.
struct App {
    lang: Lang,
    shape: String,
    /// Le lecteur de surface qui a parcouru les fichiers; `None` sans détecteur pour le langage.
    reader: Option<String>,
    has_cli: bool,
    has_server: bool,
}

/// La raison du site que laisse un fichier que ses liens mènent hors du dépôt.
const OUTSIDE: &str = "the file is a link that leaves the repository; it is not read";

/// Le fichier `path` du dépôt est-il encore sous `root` une fois ses liens résolus? Un fichier
/// absent l'est: il ne s'ouvrira pas.
pub(crate) fn stays_inside(root: &Path, path: &str) -> bool {
    root.canonicalize()
        .map_or(true, |real| resolves_under(&real, root, path))
}

/// Le texte du fichier `path` du dépôt, s'il se lit et reste sous `root` une fois ses liens
/// résolus. Les manifestes passent par ici: un lien qui sort du dépôt n'est pas ouvert.
pub(crate) fn read_inside(root: &Path, path: &str) -> Option<String> {
    stays_inside(root, path)
        .then(|| std::fs::read_to_string(root.join(path)).ok())
        .flatten()
}

/// `stays_inside` quand la racine résolue `real` est déjà connue.
fn resolves_under(real: &Path, root: &Path, path: &str) -> bool {
    root.join(path)
        .canonicalize()
        .map_or(true, |full| full.starts_with(real))
}

/// Ce que le registre lit d'un fichier.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Depth {
    /// Tout: exports, chemins d'erreur et surface. Les fichiers de l'inventaire et ceux qu'un
    /// fichier lu importe.
    Whole,
    /// La surface seulement: un fichier de configuration que la découverte écarte par son nom.
    /// Ce qu'il exporte ou lève est la configuration d'un outil, pas une fonction de
    /// l'application; ce qu'il lit de l'environnement compte.
    Surface,
}

struct Reader<'a> {
    root: &'a Path,
    /// La racine une fois ses liens résolus, pour juger où mène chaque fichier.
    real_root: Option<std::path::PathBuf>,
    lang: Lang,
    detector: Option<Detector<'a>>,
    /// Les noms des paquets Python du dépôt (un dossier qui contient `__init__.py`).
    own: &'a HashSet<String>,
}

impl Reader<'_> {
    /// Lit un fichier et rend les spécificateurs de ses imports, pour la fermeture.
    fn read(
        &self,
        inv: &mut Inventory,
        path: &str,
        unit: Option<&str>,
        depth: Depth,
    ) -> Vec<Import> {
        // Tout fichier du registre s'ouvre ici: un lien qui mène hors du dépôt n'est pas suivi,
        // d'où qu'il vienne (un import, un manifeste, la découverte).
        if self
            .real_root
            .as_deref()
            .is_some_and(|real| !resolves_under(real, self.root, path))
        {
            inv.site_at(depth, path, 1, OUTSIDE);
            return Vec::new();
        }
        let Ok(text) = std::fs::read_to_string(self.root.join(path)) else {
            inv.site_at(depth, path, 1, "the file could not be read as text");
            return Vec::new();
        };
        let facts = match self.lang {
            Lang::Ts => ts_file::read(path, &text),
            Lang::Python => py_file::read(path, &text, self.own),
            lang => other_facts(lang, path, &text),
        };
        if facts.parse_errors > 0 {
            inv.site_at(
                depth,
                path,
                1,
                &format!(
                    "{} syntax error(s): what this file offers may be missing",
                    facts.parse_errors
                ),
            );
        }
        for (line, reason) in &facts.unreadable {
            inv.site_at(depth, path, *line, reason);
        }
        if depth == Depth::Whole {
            self.record(inv, path, unit, facts);
        }
        if let Some(detect) = self.detector {
            self.surface(inv, path, unit, detect(path, &text));
        }
        self.imports(path, &text)
    }

    /// Les spécificateurs littéraux ou non que le fichier importe, lus par le scanneur existant.
    fn imports(&self, path: &str, text: &str) -> Vec<Import> {
        let lang = self.lang;
        let scanned = match lang {
            Lang::Ts | Lang::Python => facts::on_stack_for(text, &|| match lang {
                Lang::Ts => crate::ts::scan::scan(path, text),
                _ => crate::lang::scan(Lang::Python, path, text),
            }),
            // Les autres langages n'ont pas de fermeture (`Resolver::follow` les ignore): leurs
            // fichiers sont tous dans l'inventaire de la découverte, et `export_limit` dit ce que
            // leur lecture laisse de côté.
            _ => return Vec::new(),
        };
        scanned
            .imports
            .into_iter()
            .map(|i| Import {
                line: first_line_with(text, &i.specifier),
                specifier: i.specifier,
                type_only: i.type_only,
            })
            .collect()
    }

    fn record(&self, inv: &mut Inventory, path: &str, unit: Option<&str>, facts: FileFacts) {
        let ast = ast_errors(self.lang);
        for n in facts.named {
            inv.exports.push(draft(
                Family::Export,
                export_id(path, &n.name),
                &n.name,
                path,
                n.line,
                unit,
                n.detail.clone(),
            ));
            if !ast {
                inv.raisers.push((n.name, path.to_string(), n.line));
            }
        }
        for (line, reason) in facts.unresolved {
            inv.site(Family::Export, path, line, &reason);
        }
        for (line, spec) in facts.relative_reexports {
            inv.reexports.push((path.to_string(), line, spec));
        }
        for r in facts.raises {
            inv.errors.push(draft(
                Family::ErrorPath,
                error_id(path, &r.owner, &r.statement),
                &r.owner,
                path,
                r.line,
                unit,
                Some(r.statement),
            ));
        }
    }

    fn surface(&self, inv: &mut Inventory, path: &str, unit: Option<&str>, surface: Surface) {
        for found in &surface.found {
            if let Some(id) = surface_id(found, path) {
                inv.surface.push(draft(
                    found.family,
                    id,
                    &found.name,
                    path,
                    found.line,
                    unit,
                    found.detail.clone(),
                ));
            }
        }
        for u in &surface.unresolved {
            inv.site(u.family, path, u.line, &u.reason);
        }
        inv.recognised.extend(surface.recognised);
        inv.pending_packages.extend(surface.unknown_packages);
    }
}

/// Un import lu dans un fichier, pour la fermeture.
struct Import {
    specifier: String,
    type_only: bool,
    /// La première ligne qui contient le spécificateur (1 à défaut).
    line: u32,
}

fn first_line_with(text: &str, needle: &str) -> u32 {
    text.lines()
        .position(|l| l.contains(needle))
        .map_or(1, |i| u32::try_from(i + 1).unwrap_or(1))
}

/// Ce que la lecture d'un fichier d'un langage sans lecture d'arbre pour le registre rend: ses
/// fonctions (et classes) exportées.
fn other_facts(lang: Lang, path: &str, text: &str) -> FileFacts {
    let (functions, classes) = crate::lang::exports(lang, path, text);
    let mut named: Vec<facts::Named> = functions
        .into_iter()
        .map(|f| facts::Named::new(f.name, f.line, None))
        .collect();
    for class in classes {
        if class.methods.is_empty() {
            named.push(facts::Named::new(
                class.name.clone(),
                class.line,
                Some("class"),
            ));
        }
        for m in class.methods {
            named.push(facts::Named::new(
                format!("{}.{}", class.name, m.name),
                m.line,
                None,
            ));
        }
    }
    FileFacts {
        parse_errors: crate::lang::scan(lang, path, text).parse_errors,
        named,
        ..FileFacts::default()
    }
}

/// Les langages dont les chemins d'erreur se lisent dans l'arbre syntaxique.
fn ast_errors(lang: Lang) -> bool {
    matches!(lang, Lang::Ts | Lang::Python)
}

impl Inventory {
    fn site(&mut self, family: Family, file: &str, line: u32, reason: &str) {
        self.sites.push(Site {
            family,
            file: file.to_string(),
            line,
            reason: reason.to_string(),
        });
    }

    /// Un site qui peut cacher n'importe quelle famille.
    fn site_all(&mut self, file: &str, line: u32, reason: &str) {
        for family in Family::ALL {
            self.site(family, file, line, reason);
        }
    }

    /// Un site sur les familles que la lecture à cette profondeur couvre.
    fn site_at(&mut self, depth: Depth, file: &str, line: u32, reason: &str) {
        match depth {
            Depth::Whole => self.site_all(file, line, reason),
            Depth::Surface => {
                for family in SURFACE_FAMILIES {
                    self.site(family, file, line, reason);
                }
            }
        }
    }

    /// Un site par paquet inconnu et par famille de surface, au premier import dans l'ordre
    /// (chemin, ligne). `foreign`: (paquet, fichier, ligne) des paquets externes inconnus;
    /// `unfollowed`: les paquets dont un import est déjà un site « is not followed », qui couvre
    /// toutes les familles.
    fn unknown_packages(
        &mut self,
        mut foreign: Vec<(String, String, u32)>,
        unfollowed: &HashSet<String>,
    ) {
        foreign.retain(|(package, _, _)| !unfollowed.contains(package));
        foreign.sort_by(|a, b| (&a.1, a.2, &a.0).cmp(&(&b.1, b.2, &b.0)));
        // Par paquet: le premier site, et les fichiers distincts qui l'importent.
        let mut first: BTreeMap<&str, (&str, u32)> = BTreeMap::new();
        let mut importers: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
        for (package, file, line) in &foreign {
            first.entry(package).or_insert((file, *line));
            importers.entry(package).or_default().insert(file);
        }
        let sites: Vec<(String, u32, String)> = first
            .into_iter()
            .map(|(package, (file, line))| {
                let files = importers.get(package).map_or(1, BTreeSet::len);
                (
                    file.to_string(),
                    line,
                    unknown_package_reason(package, files),
                )
            })
            .collect();
        for (file, line, reason) in sites {
            for family in SURFACE_FAMILIES {
                self.site(family, &file, line, &reason);
            }
        }
    }

    fn add_gaps(&mut self, found: Vec<gaps::Gap>) {
        for gap in found {
            let (file, line) = gap
                .site
                .rsplit_once(':')
                .map_or((gap.site.as_str(), 1), |(f, l)| (f, l.parse().unwrap_or(1)));
            for family in gap.families {
                self.site(family, file, line, &gap.reason);
            }
        }
    }

    /// Un `export * from './x'` ne cache rien quand `./x` est inventorié: ses noms y sont listés.
    fn resolve_reexports(&mut self, lang: Lang, known: &HashSet<String>, bases: &[String]) {
        for (file, line, spec) in std::mem::take(&mut self.reexports) {
            let found = match lang {
                Lang::Python => python_modules(&file, &spec, bases)
                    .iter()
                    .any(|c| known.contains(c)),
                _ => ts_file::resolves(&file, &spec, known),
            };
            if !found {
                let reason =
                    format!("`{spec}` re-exports names from a file that is not in the inventory");
                self.site(Family::Export, &file, line, &reason);
            }
        }
    }

    /// Les chemins d'erreur des langages lus ligne à ligne.
    fn scan_lines(&mut self, lang: Lang, root: &Path, units: &HashMap<&str, &str>) {
        if ast_errors(lang) || self.raisers.is_empty() {
            return;
        }
        for site in crate::error_paths::raise_sites(lang, root, &self.raisers) {
            let statement = statement(&site.text);
            self.errors.push(draft(
                Family::ErrorPath,
                error_id(&site.file, &site.export, &statement),
                &site.export,
                &site.file,
                site.line,
                units.get(site.file.as_str()).copied(),
                Some(statement),
            ));
        }
    }
}

/// Les fichiers qu'un import Python peut désigner, du plus probable au moins probable. Un import
/// relatif (`.x`, `..a.b`) part du dossier du fichier; un import absolu se cherche sous chaque
/// racine de `bases` et à côté du fichier.
fn python_modules(from: &str, module: &str, bases: &[String]) -> Vec<String> {
    let dots = module.chars().take_while(|c| *c == '.').count();
    let rest = module[dots..].replace('.', "/");
    let mut dir: Vec<&str> = from.split('/').collect();
    dir.pop();
    let join = |base: &str, tail: &str| match (base.is_empty(), tail.is_empty()) {
        (_, true) => base.to_string(),
        (true, false) => tail.to_string(),
        (false, false) => format!("{base}/{tail}"),
    };
    let targets: Vec<String> = if dots > 0 {
        for _ in 1..dots {
            if dir.pop().is_none() {
                return Vec::new();
            }
        }
        vec![join(&dir.join("/"), &rest)]
    } else if rest.is_empty() {
        return Vec::new();
    } else {
        let beside = dir.join("/");
        bases
            .iter()
            .map(String::as_str)
            .chain(std::iter::once(beside.as_str()))
            .map(|base| join(base, &rest))
            .collect()
    };
    let mut out = Vec::new();
    for target in targets {
        let init = if target.is_empty() {
            "__init__.py".to_string()
        } else {
            format!("{target}/__init__.py")
        };
        // `from . import x` (rien après les points) désigne le paquet, pas un module du même nom.
        if !rest.is_empty() {
            out.push(format!("{target}.py"));
        }
        out.push(init);
    }
    let mut seen = HashSet::new();
    out.retain(|c| seen.insert(c.clone()));
    out
}

fn draft(
    family: Family,
    id: String,
    name: &str,
    file: &str,
    line: u32,
    unit: Option<&str>,
    detail: Option<String>,
) -> Draft {
    Draft {
        file: file.to_string(),
        line,
        obligation: Obligation {
            id,
            family,
            name: name.to_string(),
            site: format!("{file}:{line}"),
            unit: unit.map(str::to_string),
            detail,
        },
    }
}

pub(crate) fn export_id(file: &str, name: &str) -> String {
    format!("export:{file}#{name}")
}

/// L'identifiant d'une commande, d'un drapeau, d'une route ou d'une variable; `None` pour les
/// familles qui ne viennent pas d'un détecteur de surface. Commande, drapeau et route portent le
/// fichier qui les déclare, pas un paquet: deux fichiers peuvent avoir la même commande, et le
/// chemin ne change pas quand on ajoute un paquet. Une variable d'environnement est globale.
fn surface_id(found: &Found, file: &str) -> Option<String> {
    let name = &found.name;
    match (found.family, &found.scope) {
        (Family::Command, _) => Some(format!("command:{file}#{name}")),
        (Family::Flag, Some(command)) => Some(format!("flag:{file}#{command}/{name}")),
        (Family::Flag, None) => Some(format!("flag:{file}#{name}")),
        (Family::Route, _) => Some(format!("route:{file}#{name}")),
        (Family::Env, _) => Some(format!("env:{name}")),
        (Family::Export | Family::ErrorPath, _) => None,
    }
}

static RAISING: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b(?:throw|raise)\b").expect("valid regex"));

/// L'instruction qui lève l'erreur dans une ligne lue sans arbre: à partir du mot-clé, espaces
/// réduits à un seul.
fn statement(line: &str) -> String {
    let from = RAISING.find(line).map_or(0, |m| m.start());
    facts::collapse(&line[from..])
}

fn error_id(file: &str, owner: &str, statement: &str) -> String {
    let slug: String = statement.chars().take(SLUG_LENGTH).collect();
    format!("error:{file}#{owner}:{slug}")
}

/// Garde une obligation par identifiant: la première dans l'ordre des sources.
fn dedupe(mut drafts: Vec<Draft>) -> Vec<Draft> {
    drafts.sort_by(|a, b| (&a.file, a.line).cmp(&(&b.file, b.line)));
    let mut seen = HashSet::new();
    drafts.retain(|d| seen.insert(d.obligation.id.clone()));
    drafts
}

/// Les obligations de surface: une variable d'environnement n'a qu'un identifiant (la première
/// lecture dans l'ordre des sources est son site); les autres ne fusionnent que lorsque c'est la
/// même déclaration du même fichier (même identifiant, même ligne). Deux déclarations distinctes
/// de même nom dans un fichier restent deux obligations, `~2`, `~3`...
fn dedupe_surface(mut drafts: Vec<Draft>) -> Vec<Draft> {
    drafts.sort_by(|a, b| (&a.file, a.line).cmp(&(&b.file, b.line)));
    let mut env = HashSet::new();
    let mut declared = HashSet::new();
    drafts.retain(|d| {
        if d.obligation.family == Family::Env {
            env.insert(d.obligation.id.clone())
        } else {
            declared.insert((d.obligation.id.clone(), d.line))
        }
    });
    disambiguate(drafts)
}

/// Rend les identifiants uniques en suffixant `~2`, `~3`... les suivants, dans l'ordre des sources.
/// Deux instructions identiques d'une même fonction sont deux obligations.
fn disambiguate(mut drafts: Vec<Draft>) -> Vec<Draft> {
    drafts.sort_by(|a, b| (&a.file, a.line).cmp(&(&b.file, b.line)));
    let mut seen: HashMap<String, usize> = HashMap::new();
    for d in &mut drafts {
        let n = seen.entry(d.obligation.id.clone()).or_insert(0);
        *n += 1;
        if *n > 1 {
            d.obligation.id = format!("{}~{n}", d.obligation.id);
        }
    }
    drafts
}

fn assemble(inventory: Inventory, context: &App) -> Ledger {
    let recognised = inventory.recognised;
    let mut obligations: Vec<Obligation> = dedupe(inventory.exports)
        .into_iter()
        .chain(dedupe_surface(inventory.surface))
        .chain(disambiguate(inventory.errors))
        .map(|d| d.obligation)
        .collect();
    obligations.sort_by(|a, b| a.family.cmp(&b.family).then_with(|| a.id.cmp(&b.id)));

    let mut sites = inventory.sites;
    sites.sort();
    sites.dedup();
    let unresolved: Vec<Unresolved> = sites.into_iter().map(Site::into_unresolved).collect();

    let families = Family::ALL
        .iter()
        .map(|&family| family_report(family, context, &recognised, &obligations, &unresolved))
        .collect();
    Ledger {
        schema: SCHEMA.to_string(),
        language: context.lang,
        shape: context.shape.clone(),
        families,
        obligations,
        unresolved,
    }
}

/// Les détecteurs qui ont lu une famille.
fn detectors(
    family: Family,
    context: &App,
    recognised: &BTreeSet<(Family, String)>,
) -> Vec<String> {
    let lang = context.lang.name().to_lowercase();
    match family {
        Family::Export => vec![match context.lang {
            Lang::Ts => "oxc-exports".to_string(),
            Lang::Python => "tree-sitter-exports".to_string(),
            _ => format!("{lang}-function-exports"),
        }],
        Family::ErrorPath => match context.lang {
            Lang::Ts => vec!["oxc-throw".to_string()],
            Lang::Python => vec!["tree-sitter-raise".to_string()],
            lang if crate::error_paths::reads_raises(lang) => vec!["line-scan-raise".to_string()],
            _ => Vec::new(),
        },
        // Le lecteur qui a parcouru les fichiers, puis les bibliothèques reconnues.
        _ => context
            .reader
            .iter()
            .cloned()
            .chain(libraries(family, recognised))
            .collect(),
    }
}

/// Les bibliothèques reconnues en service pour une famille.
fn libraries(family: Family, recognised: &BTreeSet<(Family, String)>) -> Vec<String> {
    recognised
        .iter()
        .filter(|(f, _)| *f == family)
        .map(|(_, name)| name.clone())
        .collect()
}

fn family_report(
    family: Family,
    context: &App,
    recognised: &BTreeSet<(Family, String)>,
    obligations: &[Obligation],
    unresolved: &[Unresolved],
) -> FamilyReport {
    let own: Vec<&Unresolved> = unresolved.iter().filter(|u| u.family == family).collect();
    let detectors = detectors(family, context, recognised);
    let libraries = libraries(family, recognised);
    let evidence = Evidence {
        recognised: &libraries,
        lang: context.lang,
        shape: &context.shape,
        has_detector: context.reader.is_some(),
        has_cli: context.has_cli,
        has_server: context.has_server,
        found: obligations.iter().filter(|o| o.family == family).count(),
        unresolved: own.len(),
        first_unresolved: own.first().map(|u| u.site.as_str()),
    };
    let (completeness, reason) = completeness(family, &evidence);
    let count = evidence.found;
    FamilyReport {
        family,
        completeness,
        count,
        reason,
        detectors,
    }
}

/// Ce qu'on sait d'une famille quand on décide si elle est complète.
struct Evidence<'a> {
    lang: Lang,
    shape: &'a str,
    /// Un détecteur de surface a lu les fichiers.
    has_detector: bool,
    /// Un point d'entrée de commande existe (manifeste ou code).
    has_cli: bool,
    has_server: bool,
    /// Ce qui a lu la famille. Pour les commandes et les drapeaux: les parseurs d'arguments vus
    /// en service, qu'ils déclarent quelque chose ou non.
    recognised: &'a [String],
    /// Obligations de la famille.
    found: usize,
    /// Sites non énumérés qui concernent la famille, et le premier d'entre eux dans l'ordre des
    /// lignes.
    unresolved: usize,
    first_unresolved: Option<&'a str>,
}

fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// `partial` (ou `unknown` sans rien de trouvé) quand des sites n'ont pas pu être énumérés.
fn from_unresolved(e: &Evidence, what: &str) -> Option<(Completeness, Option<String>)> {
    if e.unresolved == 0 {
        return None;
    }
    let completeness = if e.found > 0 {
        Completeness::Partial
    } else {
        Completeness::Unknown
    };
    let first = e.first_unresolved.unwrap_or("?");
    Some((
        completeness,
        Some(format!(
            "{} {what} (first at {first})",
            plural(e.unresolved, "site", "sites")
        )),
    ))
}

/// Ce que la lecture des exports d'un langage sans lecture d'arbre laisse de côté. `None`:
/// la lecture couvre tout ce que le langage exporte.
fn export_limit(lang: Lang) -> Option<&'static str> {
    match lang {
        Lang::Ts | Lang::Python => None,
        Lang::C => Some(
            "the C scan lists non-static function definitions in .c files; global variables, \
             macros, types and header declarations are not listed",
        ),
        Lang::Csharp => Some(
            "the C# scan lists public static methods of public classes; instance methods, \
             properties, constants and types are not listed",
        ),
        Lang::Go => Some(
            "the Go scan lists exported top-level functions; methods, types, constants and \
             variables are not listed",
        ),
        Lang::Java => Some(
            "the Java scan lists public static methods of public top-level classes; instance \
             methods, constructors, fields and nested types are not listed",
        ),
        Lang::Kotlin => Some(
            "the Kotlin scan lists JVM-visible functions; classes, properties and objects are \
             not listed",
        ),
        Lang::Php => Some(
            "the PHP scan lists functions and public static methods; instance methods, \
             constants and classes are not listed",
        ),
        Lang::Powershell => Some(
            "the PowerShell scan lists functions; variables, aliases and classes are not listed",
        ),
        Lang::Ruby => Some(
            "the Ruby scan lists module functions (`def self.x`, `module_function`); instance \
             methods, constants and classes are not listed",
        ),
        Lang::Swift => Some(
            "the Swift scan lists top-level functions that are not `private` or `fileprivate`; \
             methods, functions in an `extension`, properties and types are not listed",
        ),
    }
}

/// La règle qui décide si une famille est complète, sans lire un seul fichier.
fn completeness(family: Family, e: &Evidence) -> (Completeness, Option<String>) {
    match family {
        Family::Export => export_family(e),
        Family::ErrorPath => error_family(e),
        Family::Command | Family::Flag | Family::Route | Family::Env => surface_family(family, e),
    }
}

fn export_family(e: &Evidence) -> (Completeness, Option<String>) {
    let gap = from_unresolved(e, "could not be enumerated");
    match (gap, export_limit(e.lang)) {
        (Some((c, Some(reason))), Some(limit)) => (c, Some(format!("{reason}; {limit}"))),
        (Some(gap), _) => gap,
        (None, Some(limit)) => {
            let c = if e.found > 0 {
                Completeness::Partial
            } else {
                Completeness::Unknown
            };
            (c, Some(limit.to_string()))
        }
        (None, None) => (Completeness::Complete, None),
    }
}

/// Ce que la lecture des chemins d'erreur d'un langage lu dans l'arbre laisse de côté.
const ERROR_PATH_LIMIT: &str = concat!(
    "explicit failure statements of every inventoried file (throw/raise, exit calls, ",
    "rejected promises); errors raised by called code, error callbacks and HTTP error ",
    "responses are not followed"
);

fn error_family(e: &Evidence) -> (Completeness, Option<String>) {
    if !crate::error_paths::reads_raises(e.lang) {
        return (
            Completeness::Unknown,
            Some(format!("no error-path detector for {} yet", e.lang.name())),
        );
    }
    if let Some(gap) = from_unresolved(e, "could not be scanned, so error paths may be missing") {
        return gap;
    }
    if ast_errors(e.lang) {
        // Jamais `complete`: ce que les appels, les rappels d'erreur et les réponses HTTP
        // lèvent ne se lit pas dans une instruction.
        return (Completeness::Partial, Some(ERROR_PATH_LIMIT.to_string()));
    }
    (
        Completeness::Partial,
        Some(
            "a line scan of the exported functions: errors raised elsewhere or by called \
             code are not followed"
                .to_string(),
        ),
    )
}

/// Pourquoi `enumerated` n'est pas `complete`.
const NOT_A_PROOF: &str =
    "what the detectors recognise is listed; another way of declaring one would not be seen";

/// Jamais `complete`: ce que la famille contient ne se lit pas en entier dans la syntaxe.
fn surface_family(family: Family, e: &Evidence) -> (Completeness, Option<String>) {
    if !e.has_detector {
        return (
            Completeness::Unknown,
            Some(format!(
                "no {} detector for {} yet",
                family.noun(),
                e.lang.name()
            )),
        );
    }
    if let Some(found) = from_unresolved(e, "could not be enumerated") {
        return found;
    }
    if e.found > 0 {
        return (Completeness::Enumerated, Some(NOT_A_PROOF.to_string()));
    }
    // Rien de trouvé, mais un parseur d'arguments a été lu en entier sans site non énuméré: il
    // ne déclare rien de visible. Une CLI sans sous-commande ou sans drapeau est courante. Pas
    // de règle équivalente pour les routes: un framework sans aucune route reconnue est plus
    // souvent une façon de les déclarer que le détecteur ne lit pas.
    if matches!(family, Family::Command | Family::Flag) && !e.recognised.is_empty() {
        return (
            Completeness::NoneFound,
            Some(format!(
                "{} declares no {}",
                e.recognised.join(", "),
                family.noun()
            )),
        );
    }
    // Sinon l'absence ne se lit `none-found` que si le point d'entrée qui porterait cette
    // surface n'a pas été vu non plus.
    let (app, present, none_found) = match family {
        Family::Command | Family::Flag => ("CLI", e.has_cli, "no argument parser was recognised"),
        Family::Route => ("server", e.has_server, "no route was recognised"),
        _ => {
            return (
                Completeness::NoneFound,
                Some("no inventoried file reads the environment".to_string()),
            );
        }
    };
    if present {
        (
            Completeness::Unknown,
            Some(format!("the app has a {app} entry point but {none_found}")),
        )
    } else {
        (
            Completeness::NoneFound,
            Some(format!(
                "no {app} entry point in the manifests or the code (shape {})",
                e.shape
            )),
        )
    }
}

/// Écrit le registre dans `rust/OBLIGATIONS.json` du dépôt `root` (JSON indenté, retour à la
/// ligne final) et rend le chemin écrit.
pub fn write(root: &Path, ledger: &Ledger) -> Result<std::path::PathBuf> {
    let root = root
        .canonical()
        .with_context(|| format!("finding {}", root.display()))?;
    let path = root.join(LEDGER_FILE);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let json = serde_json::to_string_pretty(ledger)?;
    std::fs::write(&path, format!("{json}\n"))
        .with_context(|| format!("writing {}", path.display()))?;
    Ok(path)
}

/// Le rapport pour un humain: une ligne par famille, les sites non énumérés, un résumé.
pub fn text(ledger: &Ledger) -> String {
    let mut out = String::new();
    let _ = render(&mut out, ledger);
    out
}

fn render(out: &mut String, ledger: &Ledger) -> std::fmt::Result {
    writeln!(
        out,
        "Obligations of the original ({}, shape {})\n",
        ledger.language.name(),
        ledger.shape
    )?;
    for f in &ledger.families {
        let detectors = if f.detectors.is_empty() {
            "none".to_string()
        } else {
            f.detectors.join(", ")
        };
        let line = format!(
            "{:<10}  {:<14}  {:>5}  {}",
            f.family.label(),
            f.completeness.label(),
            f.count,
            f.reason.as_deref().unwrap_or_default()
        );
        writeln!(out, "{}", line.trim_end())?;
        writeln!(out, "{:<10}  detectors: {detectors}", "")?;
    }
    if !ledger.unresolved.is_empty() {
        writeln!(out, "\nNot enumerated:")?;
        // Un même site qui cache plusieurs familles ne s'écrit qu'une fois.
        let mut groups: Vec<((&str, &str), Vec<Family>)> = Vec::new();
        let mut index: BTreeMap<(&str, &str), usize> = BTreeMap::new();
        for u in &ledger.unresolved {
            let key = (u.site.as_str(), u.reason.as_str());
            match index.get(&key) {
                Some(&i) => groups[i].1.push(u.family),
                None => {
                    index.insert(key, groups.len());
                    groups.push((key, vec![u.family]));
                }
            }
        }
        for ((site, reason), families) in groups.iter().take(SHOWN_UNRESOLVED) {
            let who = if families.len() == Family::ALL.len() {
                "all".to_string()
            } else {
                families
                    .iter()
                    .map(|f| f.label())
                    .collect::<Vec<_>>()
                    .join(",")
            };
            writeln!(out, "  {who}  {site}  {reason}")?;
        }
        let more = groups.len().saturating_sub(SHOWN_UNRESOLVED);
        if more > 0 {
            writeln!(out, "  ... and {more} more (see --json)")?;
        }
    }
    let open = ledger
        .families
        .iter()
        .filter(|f| f.completeness.is_open())
        .count();
    let state = match open {
        0 => "no family has a site that could not be enumerated".to_string(),
        1 => "1 family is not fully enumerated".to_string(),
        n => format!("{n} families are not fully enumerated"),
    };
    writeln!(
        out,
        "\n{}; {state}",
        plural(ledger.obligations.len(), "obligation", "obligations")
    )?;
    let unproven: Vec<&str> = ledger
        .families
        .iter()
        .filter(|f| f.completeness.needs_attestation())
        .map(|f| f.family.label())
        .collect();
    if !unproven.is_empty() {
        writeln!(
            out,
            "{} rest on what the detectors recognise, which proves nothing about the rest: \
             a person attests them",
            unproven.join(", ")
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn evidence(lang: Lang, found: usize, unresolved: usize) -> Evidence<'static> {
        Evidence {
            lang,
            shape: "library",
            has_detector: matches!(lang, Lang::Ts | Lang::Python),
            has_cli: false,
            has_server: false,
            recognised: &[],
            found,
            unresolved,
            first_unresolved: (unresolved > 0).then_some("src/a.ts:3"),
        }
    }

    fn rule(family: Family, e: &Evidence) -> Completeness {
        completeness(family, e).0
    }

    #[test]
    fn a_language_without_a_detector_is_unknown_never_none_found() {
        for family in [Family::Command, Family::Flag, Family::Route, Family::Env] {
            let (c, reason) = completeness(family, &evidence(Lang::Go, 0, 0));
            assert_eq!(c, Completeness::Unknown);
            let reason = reason.unwrap();
            assert!(
                reason.contains("Go") && reason.contains(family.noun()),
                "{reason}"
            );
        }
    }

    #[test]
    fn unresolved_sites_make_a_family_partial_or_unknown() {
        for family in [Family::Command, Family::Flag, Family::Route, Family::Env] {
            let (c, reason) = completeness(family, &evidence(Lang::Ts, 2, 3));
            assert_eq!(c, Completeness::Partial);
            let reason = reason.unwrap();
            assert!(
                reason.contains("3 sites") && reason.contains("src/a.ts:3"),
                "{reason}"
            );
            assert_eq!(
                rule(family, &evidence(Lang::Python, 0, 1)),
                Completeness::Unknown
            );
        }
    }

    #[test]
    fn nothing_found_is_none_found_only_without_the_entry_point() {
        for lang in [Lang::Ts, Lang::Python] {
            assert_eq!(
                completeness(Family::Env, &evidence(lang, 0, 0)),
                (
                    Completeness::NoneFound,
                    Some("no inventoried file reads the environment".to_string())
                )
            );
            for family in [Family::Command, Family::Flag, Family::Route] {
                let (c, reason) = completeness(family, &evidence(lang, 0, 0));
                assert_eq!(c, Completeness::NoneFound);
                assert!(reason.unwrap().contains("entry point"));
            }
            let mut cli = evidence(lang, 0, 0);
            cli.has_cli = true;
            for family in [Family::Command, Family::Flag] {
                let (c, reason) = completeness(family, &cli);
                assert_eq!(c, Completeness::Unknown);
                assert!(
                    reason
                        .unwrap()
                        .contains("no argument parser was recognised")
                );
            }
            assert_eq!(rule(Family::Route, &cli), Completeness::NoneFound);
            let mut server = evidence(lang, 0, 0);
            server.has_server = true;
            let (c, reason) = completeness(Family::Route, &server);
            assert_eq!(c, Completeness::Unknown);
            assert!(reason.unwrap().contains("no route was recognised"));
            assert_eq!(rule(Family::Command, &server), Completeness::NoneFound);
        }
    }

    #[test]
    fn a_parser_seen_in_use_makes_nothing_found_none_found_not_unknown() {
        let parser = ["commander".to_string()];
        for lang in [Lang::Ts, Lang::Python] {
            for has_cli in [false, true] {
                let mut cli = evidence(lang, 0, 0);
                cli.has_cli = has_cli;
                cli.recognised = &parser;
                for family in [Family::Command, Family::Flag] {
                    let (c, reason) = completeness(family, &cli);
                    assert_eq!(c, Completeness::NoneFound);
                    let reason = reason.unwrap();
                    assert!(
                        reason.contains("commander declares no") && reason.contains(family.noun()),
                        "{reason}"
                    );
                }
            }
            // Un site non énuméré l'emporte sur le parseur reconnu.
            let mut gap = evidence(lang, 0, 1);
            gap.has_cli = true;
            gap.recognised = &parser;
            assert_eq!(rule(Family::Flag, &gap), Completeness::Unknown);
            // Un framework reconnu sans route ne prouve rien.
            let mut server = evidence(lang, 0, 0);
            server.has_server = true;
            server.recognised = &parser;
            assert_eq!(rule(Family::Route, &server), Completeness::Unknown);
        }
    }

    #[test]
    fn a_surface_family_with_items_and_no_gap_is_enumerated_never_complete() {
        for family in [Family::Command, Family::Flag, Family::Route, Family::Env] {
            assert_eq!(
                completeness(family, &evidence(Lang::Ts, 4, 0)),
                (Completeness::Enumerated, Some(NOT_A_PROOF.to_string()))
            );
        }
    }

    /// Aucune preuve d'entrée ne fait dire `complete` à une famille de surface: ni les
    /// éléments trouvés, ni un parseur reconnu, ni un point d'entrée absent.
    #[test]
    fn no_evidence_makes_a_surface_family_complete() {
        let parser = ["commander".to_string()];
        for family in [Family::Command, Family::Flag, Family::Route, Family::Env] {
            for lang in [Lang::Ts, Lang::Python, Lang::Go] {
                for found in [0, 3] {
                    for unresolved in [0, 2] {
                        for (has_cli, has_server) in
                            [(false, false), (true, false), (false, true), (true, true)]
                        {
                            for recognised in [&[][..], &parser[..]] {
                                let mut e = evidence(lang, found, unresolved);
                                e.has_cli = has_cli;
                                e.has_server = has_server;
                                e.recognised = recognised;
                                let c = rule(family, &e);
                                assert_ne!(c, Completeness::Complete, "{family:?} {lang:?}");
                                assert_eq!(
                                    c.is_open(),
                                    unresolved > 0 || !e.has_detector || {
                                        found == 0
                                            && match family {
                                                Family::Command | Family::Flag => {
                                                    has_cli && recognised.is_empty()
                                                }
                                                Family::Route => has_server,
                                                _ => false,
                                            }
                                    },
                                    "{family:?} {lang:?} found {found} unresolved {unresolved}"
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn exports_are_complete_only_for_languages_read_in_full() {
        assert_eq!(
            completeness(Family::Export, &evidence(Lang::Ts, 5, 0)),
            (Completeness::Complete, None)
        );
        assert_eq!(
            completeness(Family::Export, &evidence(Lang::Python, 0, 0)),
            (Completeness::Complete, None)
        );
        assert_eq!(
            rule(Family::Export, &evidence(Lang::Ts, 5, 2)),
            Completeness::Partial
        );
        assert_eq!(
            rule(Family::Export, &evidence(Lang::Ts, 0, 2)),
            Completeness::Unknown
        );
        for lang in [
            Lang::C,
            Lang::Csharp,
            Lang::Go,
            Lang::Java,
            Lang::Kotlin,
            Lang::Php,
            Lang::Powershell,
            Lang::Ruby,
            Lang::Swift,
        ] {
            let (c, reason) = completeness(Family::Export, &evidence(lang, 3, 0));
            assert_eq!(c, Completeness::Partial, "{lang:?}");
            assert!(reason.unwrap().contains(lang.name()), "{lang:?}");
            // Un site non énuméré s'ajoute à la limite du langage au lieu de la remplacer.
            let (_, both) = completeness(Family::Export, &evidence(lang, 3, 1));
            let both = both.unwrap();
            assert!(
                both.contains("first at") && both.contains("not listed"),
                "{both}"
            );
        }
    }

    #[test]
    fn error_paths_are_never_complete() {
        let (c, reason) = completeness(Family::ErrorPath, &evidence(Lang::C, 0, 0));
        assert_eq!(c, Completeness::Unknown);
        assert!(reason.unwrap().contains("C yet"));
        let (c, reason) = completeness(Family::ErrorPath, &evidence(Lang::Go, 3, 0));
        assert_eq!(c, Completeness::Partial);
        assert!(reason.unwrap().contains("line scan"));
        for lang in [Lang::Ts, Lang::Python] {
            // Jamais `complete`: au mieux `partial`, avec la limite de la lecture.
            let (c, reason) = completeness(Family::ErrorPath, &evidence(lang, 3, 0));
            assert_eq!(c, Completeness::Partial);
            assert!(reason.unwrap().contains("explicit failure statements"));
            assert_eq!(
                rule(Family::ErrorPath, &evidence(lang, 0, 0)),
                Completeness::Partial
            );
            let (c, reason) = completeness(Family::ErrorPath, &evidence(lang, 3, 1));
            assert_eq!(c, Completeness::Partial);
            assert!(reason.unwrap().contains("error paths may be missing"));
        }
    }

    fn found(family: Family, name: &str, scope: Option<&str>) -> Found {
        Found {
            family,
            name: name.to_string(),
            line: 1,
            scope: scope.map(str::to_string),
            detail: None,
        }
    }

    #[test]
    fn ids_carry_no_line_number_and_name_the_file_that_declares_them() {
        let id = |f: Found| surface_id(&f, "src/cli.ts").unwrap();
        assert_eq!(
            id(found(Family::Command, "build", None)),
            "command:src/cli.ts#build"
        );
        assert_eq!(
            id(found(Family::Flag, "--out", Some("build"))),
            "flag:src/cli.ts#build/--out"
        );
        assert_eq!(
            id(found(Family::Flag, "--verbose", None)),
            "flag:src/cli.ts#--verbose"
        );
        assert_eq!(
            id(found(Family::Route, "GET /users/:id", None)),
            "route:src/cli.ts#GET /users/:id"
        );
        // Une variable d'environnement est globale: le fichier ne fait pas partie de son identifiant.
        assert_eq!(id(found(Family::Env, "HOME", None)), "env:HOME");
        assert!(surface_id(&found(Family::Export, "f", None), "a.ts").is_none());
        assert_eq!(
            export_id("src/a.ts", "Stack.push"),
            "export:src/a.ts#Stack.push"
        );
    }

    #[test]
    fn the_error_slug_is_the_raising_statement_cut_to_sixty_characters() {
        assert_eq!(
            statement("if (!s) {   throw new   Error('empty')  }"),
            "throw new Error('empty') }"
        );
        assert_eq!(
            statement("return 0, errors.New(\"x\")"),
            "return 0, errors.New(\"x\")"
        );
        let long = format!("raise ValueError('{}')", "x".repeat(100));
        let id = error_id("a.py", "parse", &statement(&long));
        let slug = id.strip_prefix("error:a.py#parse:").unwrap();
        assert_eq!(slug.chars().count(), SLUG_LENGTH);
        assert!(slug.starts_with("raise ValueError('xxx"));
    }

    fn at(file: &str, line: u32, id: &str) -> Draft {
        draft(
            Family::ErrorPath,
            id.to_string(),
            "f",
            file,
            line,
            None,
            None,
        )
    }

    fn ids(drafts: &[Draft]) -> Vec<(&str, u32, &str)> {
        drafts
            .iter()
            .map(|d| (d.file.as_str(), d.line, d.obligation.id.as_str()))
            .collect()
    }

    #[test]
    fn identical_ids_are_numbered_in_source_order() {
        let drafts = vec![
            at("b.ts", 1, "x"),
            at("a.ts", 9, "x"),
            at("a.ts", 10, "x"),
            at("a.ts", 2, "x"),
            at("a.ts", 5, "y"),
        ];
        let out = disambiguate(drafts);
        // Les lignes se comparent comme des nombres: 9 avant 10.
        assert_eq!(
            ids(&out),
            [
                ("a.ts", 2, "x"),
                ("a.ts", 5, "y"),
                ("a.ts", 9, "x~2"),
                ("a.ts", 10, "x~3"),
                ("b.ts", 1, "x~4"),
            ]
        );
    }

    #[test]
    fn the_same_surface_item_found_twice_keeps_its_first_site() {
        let drafts = vec![
            at("b.ts", 1, "env:A"),
            at("a.ts", 20, "env:A"),
            at("a.ts", 3, "env:B"),
            at("a.ts", 7, "env:A"),
        ];
        let out = dedupe(drafts);
        assert_eq!(ids(&out), [("a.ts", 3, "env:B"), ("a.ts", 7, "env:A")]);
    }

    #[test]
    fn surface_declarations_merge_only_when_they_are_the_same_one() {
        let surface = |file: &str, line, id: &str, family| {
            draft(family, id.to_string(), "n", file, line, None, None)
        };
        let drafts = vec![
            // La même déclaration vue deux fois: une seule obligation.
            surface("a.ts", 4, "command:a.ts#run", Family::Command),
            surface("a.ts", 4, "command:a.ts#run", Family::Command),
            // Deux déclarations de même nom dans un fichier: deux obligations.
            surface("a.ts", 9, "command:a.ts#run", Family::Command),
            // Une variable lue dans deux fichiers: une obligation, au premier site.
            surface("b.ts", 2, "env:HOME", Family::Env),
            surface("a.ts", 30, "env:HOME", Family::Env),
        ];
        let out = dedupe_surface(drafts);
        assert_eq!(
            ids(&out),
            [
                ("a.ts", 4, "command:a.ts#run"),
                ("a.ts", 9, "command:a.ts#run~2"),
                ("a.ts", 30, "env:HOME"),
            ]
        );
    }

    #[test]
    fn sites_are_ordered_by_line_number_not_by_text() {
        let site = |line| Site {
            family: Family::Export,
            file: "a.ts".into(),
            line,
            reason: "r".into(),
        };
        let mut sites = [site(10), site(3), site(9)];
        sites.sort();
        let lines: Vec<u32> = sites.iter().map(|s| s.line).collect();
        assert_eq!(lines, [3, 9, 10]);
    }

    #[test]
    fn python_imports_name_the_files_they_may_mean() {
        let bases = vec![String::new(), "src".to_string()];
        assert_eq!(
            python_modules("pkg/a.py", ".b", &bases),
            ["pkg/b.py", "pkg/b/__init__.py"]
        );
        assert_eq!(python_modules("pkg/a.py", ".", &bases), ["pkg/__init__.py"]);
        assert_eq!(
            python_modules("pkg/a.py", "..top", &bases),
            ["top.py", "top/__init__.py"]
        );
        assert!(python_modules("top.py", "..x", &bases).is_empty());
        assert_eq!(
            python_modules("main.py", "pkg.mod", &bases),
            [
                "pkg/mod.py",
                "pkg/mod/__init__.py",
                "src/pkg/mod.py",
                "src/pkg/mod/__init__.py",
            ]
        );
    }

    fn sample(files: &[(&str, &str)], tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "rust-anything-obligations-{}-{tag}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        for (path, text) in files {
            let full = dir.join(path);
            std::fs::create_dir_all(full.parent().unwrap()).unwrap();
            std::fs::write(full, text).unwrap();
        }
        dir
    }

    fn family(ledger: &Ledger, family: Family) -> &FamilyReport {
        ledger.families.iter().find(|f| f.family == family).unwrap()
    }

    #[test]
    fn a_ledger_is_deterministic_and_holds_no_absolute_path() {
        let dir = sample(
            &[
                ("package.json", "{\"name\":\"t\",\"version\":\"1.0.0\"}"),
                (
                    "src/a.ts",
                    "export function parse(s: string) {\n  if (!s) throw new Error('empty')\n  if (s === 'x') throw new Error('x')\n  return s\n}\nexport const VERSION = 3\n",
                ),
                ("src/b.ts", "export function ok(n: number) { return n }\n"),
            ],
            "determinism",
        );
        let first = serde_json::to_string_pretty(&ledger(&dir, None).unwrap()).unwrap();
        let second = serde_json::to_string_pretty(&ledger(&dir, None).unwrap()).unwrap();
        let again: Ledger = serde_json::from_str(&first).unwrap();
        let shown = dir.to_string_lossy().replace('\\', "/");
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(first, second);
        assert!(!first.contains(&shown) && !first.contains('\\'), "{first}");
        let ids: Vec<&str> = again.obligations.iter().map(|o| o.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "export:src/a.ts#VERSION",
                "export:src/a.ts#parse",
                "export:src/b.ts#ok",
                "error:src/a.ts#parse:throw new Error('empty')",
                "error:src/a.ts#parse:throw new Error('x')",
            ]
        );
        assert!(again.unresolved.is_empty(), "{:?}", again.unresolved);
        assert_eq!(
            family(&again, Family::Export).completeness,
            Completeness::Complete
        );
        assert_eq!(
            family(&again, Family::ErrorPath).completeness,
            Completeness::Partial
        );
    }

    #[test]
    fn an_injected_detector_feeds_the_whole_pipeline() {
        let dir = sample(
            &[
                ("package.json", "{\"name\":\"t\",\"version\":\"1.0.0\"}"),
                ("src/a.ts", "export function f() { return 1 }\n"),
            ],
            "injected",
        );
        let detector = |path: &str, _text: &str| {
            let mut surface = Surface::default();
            surface.found.push(Found {
                family: Family::Env,
                name: "TOKEN".into(),
                line: 1,
                scope: None,
                detail: None,
            });
            surface.found.push(Found {
                family: Family::Env,
                name: "TOKEN".into(),
                line: 9,
                scope: None,
                detail: None,
            });
            surface.unresolved.push(surface::UnresolvedInFile {
                family: Family::Route,
                line: 2,
                reason: format!("dynamic route in {path}"),
            });
            surface.recognised.insert((Family::Env, "fake".into()));
            surface
        };
        let out = ledger_with(&dir, None, &detector).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        let env: Vec<&str> = out
            .obligations
            .iter()
            .filter(|o| o.family == Family::Env)
            .map(|o| o.id.as_str())
            .collect();
        assert_eq!(env, ["env:TOKEN"]);
        let route = family(&out, Family::Route);
        assert_eq!(route.completeness, Completeness::Unknown);
        assert!(route.reason.as_deref().unwrap().contains("src/a.ts:2"));
        assert_eq!(family(&out, Family::Env).detectors, ["oxc-surface", "fake"]);
        assert_eq!(
            family(&out, Family::Env).completeness,
            Completeness::Enumerated
        );
    }
}
