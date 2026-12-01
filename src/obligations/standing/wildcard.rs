//! Les jokers de lignes: un fichier attendu d'un cas enregistré qui contient une ligne `...`, que
//! `replay` lit comme « n'importe quel nombre de lignes ». Un tel fichier ne dit pas ce que
//! l'original écrit; un port qui n'écrit rien de plus passe. La personne qui l'a mis doit le
//! savoir, et le dire par un ADR.
//!
//! Les attendus qu'on examine sont exactement ceux que `replay` compare avec `text_matches`, et ce
//! module ne refait pas la logique de `replay` pour les trouver: la liste des champs
//! (`app::CLI_TEXT_FIELDS`, `http::HTTP_TEXT_FIELDS`), l'origine de chacun (`app::expected_source`:
//! la clé du `.toml` d'abord, sinon le fichier `<nom>.<champ>`; `http::expected_file`), le dossier
//! `<nom>.out` (`app::out_dir_name`) et le drapeau `binary` sont définis à côté de `replay`, qui
//! les lit lui aussi. Ajouter un champ à ces listes l'ajoute ici.
//! - un cas de CLI: `stdout`, `stderr` et `effects`, et chaque fichier de `<nom>.out/`, sauf un
//!   fichier de flottants; quand la clé du `.toml` existe, c'est elle qui compte et le fichier
//!   voisin n'est pas lu, comme dans `replay`;
//! - un cas HTTP: `<nom>.body` et `<nom>.effects` (les en-têtes se comparent ligne à ligne, sans
//!   joker).
//!
//! Un fichier marqué `binary`, ou dont les lignes se comparent dans n'importe quel ordre
//! (`unordered` de la configuration), ou qui n'est pas de l'UTF-8, se compare sans joker.
//! `app::reads_line_wildcards` dit les deux premiers cas, et le mot `...` est défini à côté du
//! comparateur (`app::has_line_wildcard`): ici on ne fait que les appeler.
//!
//! Un cas de CLI que `app record` a écrit (une entrée dans `rust-anything.cases.json`) ne lit ses
//! jokers que dans les champs que l'enregistrement en a faits (`wild`): ailleurs une ligne `...`
//! est du texte que l'original a imprimé, comparé tel quel, et elle ne bloque pas. Un cas sans
//! entrée (écrit à la main, ou d'un enregistrement plus ancien) les lit partout. `app::wild_in`
//! le dit, à `replay` comme ici. Un cas HTTP les lit toujours.
//!
//! Ce qui s'ouvre passe par la garde des fichiers du dépôt (`evidence::open`), et rien d'autre que
//! ce que `replay` lit n'est ouvert. Un fichier qui n'est pas ouvert (un lien qui sort du dépôt, un
//! tube nommé) peut contenir un joker: c'est un élément bloquant à part entière, jamais un
//! silence, et il ne se lève pas, puisque rien ne dit ce qu'on lèverait. Ce que `replay` ignore
//! (un `<nom>.out` qui est un fichier ordinaire, ou un lien vers un fichier) ne bloque pas.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use toml_edit::DocumentMut;

use crate::app::{self, CASES_DIR};
use crate::http::{self, HTTP_DIR};

use super::super::evidence::{Opened, OpenedBytes, Sources, list, open, open_bytes};
use super::super::stays_inside;
use super::fnv16;

/// La profondeur maximale d'un dossier `<nom>.out`; au-delà, le dossier est refusé.
const MAX_DEPTH: usize = 32;

/// Un élément bloquant: un fichier attendu avec un joker, ou un fichier qu'on n'a pas pu ouvrir.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Found {
    /// `wildcard:<cas>#<champ>@<hachage du contenu>`, ou `wildcard:unread:<chemin>`.
    pub id: String,
    /// `cli:<nom>` ou `http:<nom>`; le chemin d'un fichier qui n'a pas pu être rattaché à un cas.
    pub case: String,
    pub field: String,
    /// Pourquoi le fichier n'est pas ouvert, quand c'est le cas.
    pub unread: Option<String>,
}

impl Found {
    fn wildcard(case: &str, field: &str, bytes: &[u8]) -> Self {
        Self {
            id: format!("wildcard:{case}#{field}@{}", fnv16(bytes)),
            case: case.to_string(),
            field: field.to_string(),
            unread: None,
        }
    }

    fn unread(case: &str, field: &str, path: &str, why: String) -> Self {
        Self {
            id: format!("wildcard:unread:{path}"),
            case: case.to_string(),
            field: field.to_string(),
            unread: Some(why),
        }
    }
}

/// Ce qu'une lecture des cas a à savoir de la configuration de l'enregistrement: les mêmes
/// `Normalizers` que `replay` construit, donc les mêmes réponses à « cet ordre est-il libre? » et
/// « ce fichier est-il de flottants? ». Une configuration absente ou qui ne se construit pas
/// n'exempte rien: elle ne fait que retirer des fichiers de l'examen.
struct Rules {
    norm: Option<app::Normalizers>,
    /// Ce que `app record` a gardé de chaque cas de CLI (`rust-anything.cases.json`): les champs
    /// où `replay` lit ses jokers. Un cas sans entrée les lit partout.
    recorded: BTreeMap<String, app::CaseEntry>,
}

impl Rules {
    fn new(root: &Path, sources: &Sources) -> Self {
        Self {
            norm: sources
                .config
                .as_ref()
                .and_then(|c| app::Normalizers::new(c).ok()),
            recorded: recorded(root),
        }
    }

    /// `replay` lit-il `...` comme un joker dans ce champ de ce cas de CLI? La réponse est celle
    /// de `app::wild_in`, que `replay` appelle aussi.
    fn wild_in(&self, name: &str, field: &str) -> bool {
        app::wild_in(self.recorded.get(name), field)
    }

    fn unordered(&self, name: &str, field: &str) -> bool {
        self.norm.as_ref().is_some_and(|n| n.unordered(name, field))
    }

    fn is_float_file(&self, rel: &str) -> bool {
        self.norm
            .as_ref()
            .is_some_and(|n| n.float_file(Path::new(rel)).is_some())
    }
}

/// Les fichiers attendus des cas de `sources` qui ont un joker de lignes, ou qu'on n'a pas ouverts,
/// triés par identifiant. Sans configuration lisible, rien n'est exempté de la recherche: la
/// configuration ne fait que retirer des fichiers de l'examen.
pub(super) fn scan(root: &Path, sources: &Sources) -> Vec<Found> {
    let rules = Rules::new(root, sources);
    let mut found: Vec<Found> = Vec::new();
    for case in &sources.cli {
        scan_cli(root, &rules, &case.name, &mut found);
    }
    for request in &sources.http {
        scan_http(root, &rules, &request.name, &mut found);
    }
    // Un `.toml` de cas ou un dossier de cas qu'on n'a pas ouvert: ses fichiers attendus sont
    // ceux que `replay` lirait.
    for refused in &sources.refused {
        let (path, why) = refused.split_once(": ").unwrap_or((refused, "not opened"));
        if path == CASES_DIR || path.starts_with(&format!("{CASES_DIR}/")) {
            found.push(Found::unread(path, "case", path, why.to_string()));
        }
    }
    found.sort_by(|a, b| a.id.cmp(&b.id));
    found.dedup();
    found
}

fn scan_cli(root: &Path, rules: &Rules, name: &str, found: &mut Vec<Found>) {
    let case = format!("cli:{name}");
    let base = format!("{CASES_DIR}/{name}");
    let toml = format!("{base}.toml");
    let text = match open(root, &toml) {
        Opened::Text(text) => text,
        Opened::Refused(why) => {
            found.push(Found::unread(&case, "case", &toml, why));
            return;
        }
        // Le cas a disparu entre deux lectures: il ne se rejouera pas non plus.
        Opened::Absent => return,
    };
    let doc: DocumentMut = match text.parse() {
        Ok(doc) => doc,
        Err(e) => {
            found.push(Found::unread(
                &case,
                "case",
                &toml,
                format!("does not parse: {e}"),
            ));
            return;
        }
    };
    let binary = app::case_is_binary(&doc);
    for field in app::CLI_TEXT_FIELDS {
        if !applies(rules, binary, name, field) || !rules.wild_in(name, field) {
            continue;
        }
        match app::expected_source(&doc, name, field) {
            app::ExpectedSource::Inline(text) => examine(&case, field, text.as_bytes(), found),
            app::ExpectedSource::File(file) => {
                examine_file(root, &case, field, &format!("{CASES_DIR}/{file}"), found);
            }
        }
    }
    scan_out(root, rules, name, &case, found);
}

fn scan_http(root: &Path, rules: &Rules, name: &str, found: &mut Vec<Found>) {
    let case = format!("http:{name}");
    let dir = format!("{CASES_DIR}/{HTTP_DIR}");
    let toml = format!("{dir}/{name}.toml");
    let text = match open(root, &toml) {
        Opened::Text(text) => text,
        Opened::Refused(why) => {
            found.push(Found::unread(&case, "case", &toml, why));
            return;
        }
        Opened::Absent => return,
    };
    let doc: DocumentMut = match text.parse() {
        Ok(doc) => doc,
        Err(e) => {
            found.push(Found::unread(
                &case,
                "case",
                &toml,
                format!("does not parse: {e}"),
            ));
            return;
        }
    };
    for (field, binary_applies) in http::HTTP_TEXT_FIELDS {
        // Les effets d'un cas HTTP se comparent comme du texte, même d'un cas marqué binaire.
        let binary = binary_applies && http::response_is_binary(&doc);
        if applies(rules, binary, name, field) {
            let file = format!("{dir}/{}", http::expected_file(name, field));
            examine_file(root, &case, field, &file, found);
        }
    }
}

/// Les entrées de `rust-anything.cases.json`, lues sous la garde des fichiers du dépôt et avec le
/// lecteur de `replay` (`CaseMeta::parse`). Un fichier absent, refusé ou qui ne se lit pas ne
/// donne aucune entrée: chaque cas lit alors ses jokers partout, ce qui ne retire rien de l'examen
/// (et `replay` s'arrête de lui-même sur un fichier qu'il ne lit pas).
fn recorded(root: &Path) -> BTreeMap<String, app::CaseEntry> {
    match open(root, &format!("{CASES_DIR}/{}", app::META_FILE)) {
        Opened::Text(text) => app::CaseMeta::parse(&text)
            .map(|meta| meta.cases)
            .unwrap_or_default(),
        Opened::Refused(_) | Opened::Absent => BTreeMap::new(),
    }
}

/// `compare` lira-t-il le joker dans ce champ du cas `name`, d'après `binary` et `unordered`? Pour
/// un cas de CLI, `Rules::wild_in` dit en plus si `app record` a fait des jokers de ce champ.
fn applies(rules: &Rules, binary: bool, name: &str, field: &str) -> bool {
    app::reads_line_wildcards(binary, rules.unordered(name, field))
}

/// Les fichiers de `<nom>.out/`: `replay` les compare comme du texte (jamais `binary`), sauf ceux
/// que la configuration déclare de flottants. Il ne suit pas un lien dans ce dossier, et il ne lit
/// `<nom>.out` que si c'en est un (`is_dir`, un lien vers un dossier compte): un fichier ordinaire,
/// un lien vers un fichier ou un lien cassé ne sont pas lus par `replay`, donc ne bloquent pas. Un
/// lien qui sort du dépôt reste refusé, quelle que soit sa cible: on ne sait pas ce qu'on lèverait.
fn scan_out(root: &Path, rules: &Rules, name: &str, case: &str, found: &mut Vec<Found>) {
    let dir = format!("{CASES_DIR}/{}", app::out_dir_name(name));
    match std::fs::symlink_metadata(root.join(&dir)) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
        Err(e) => {
            found.push(Found::unread(
                case,
                "out",
                &dir,
                format!("could not be examined: {e}"),
            ));
            return;
        }
        Ok(_) if !stays_inside(root, &dir) => {
            found.push(Found::unread(
                case,
                "out",
                &dir,
                "a link that leaves the repository".to_string(),
            ));
            return;
        }
        Ok(_) if !root.join(&dir).is_dir() => return,
        Ok(_) => {}
    }
    let mut files = Vec::new();
    walk(root, &dir, 0, &mut files, &mut |path, why| {
        found.push(Found::unread(case, "out", path, why));
    });
    for rel in files {
        let inside = rel.strip_prefix(&format!("{dir}/")).unwrap_or(&rel);
        // Le nom du champ est celui que `replay` donne au fichier: son chemin dans le dossier,
        // écrit comme la machine écrit les chemins.
        let field = app::file_field(&inside.split('/').collect::<PathBuf>());
        if rules.is_float_file(inside)
            || !applies(rules, false, name, &field)
            || !rules.wild_in(name, &field)
        {
            continue;
        }
        examine_file(root, case, &format!("out/{inside}"), &rel, found);
    }
}

/// Les fichiers ordinaires sous `dir`, dans un ordre fixe. Un dossier qui ne se résout pas sous la
/// racine, ou trop profond, est refusé; un lien dans le dossier n'est pas suivi, comme `replay`.
fn walk(
    root: &Path,
    dir: &str,
    depth: usize,
    files: &mut Vec<String>,
    refuse: &mut impl FnMut(&str, String),
) {
    if depth > MAX_DEPTH {
        refuse(dir, "too deep to be a folder of written files".to_string());
        return;
    }
    let names = match list(root, dir) {
        Ok(names) => names,
        Err(why) => return refuse(dir, why),
    };
    for entry in names {
        let rel = format!("{dir}/{entry}");
        match std::fs::symlink_metadata(root.join(&rel)).map(|m| m.file_type()) {
            Ok(kind) if kind.is_dir() => walk(root, &rel, depth + 1, files, refuse),
            Ok(kind) if kind.is_file() => files.push(rel),
            _ => {}
        }
    }
}

fn examine_file(root: &Path, case: &str, field: &str, rel: &str, found: &mut Vec<Found>) {
    match open_bytes(root, rel) {
        OpenedBytes::Absent => {}
        OpenedBytes::Refused(why) => found.push(Found::unread(case, field, rel, why)),
        OpenedBytes::Bytes(bytes) => examine(case, field, &bytes, found),
    }
}

/// Le contenu attendu d'un champ: un joker de lignes dans de l'UTF-8 est un élément; ce qui n'est
/// pas de l'UTF-8 se compare par octets.
fn examine(case: &str, field: &str, bytes: &[u8], found: &mut Vec<Found>) {
    if let Ok(text) = std::str::from_utf8(bytes)
        && app::has_line_wildcard(text)
    {
        found.push(Found::wildcard(case, field, bytes));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "rust-anything-wildcard-{}-{tag}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.canonicalize().unwrap()
    }

    fn write(root: &Path, rel: &str, text: &str) {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    const CASE: &str = "args = [\"run\"]\n";

    #[test]
    fn a_wildcard_in_each_compared_file_is_found_and_nowhere_else() {
        let root = scratch("fields");
        write(&root, "rust/app-cases/a.toml", CASE);
        write(&root, "rust/app-cases/a.stdout", "x\n...\ny\n");
        write(&root, "rust/app-cases/a.stderr", "plain\n");
        write(&root, "rust/app-cases/a.effects", "...\n");
        write(&root, "rust/app-cases/a.out/sub/f.txt", "a\n...\n");
        write(
            &root,
            "rust/app-cases/a.out/ok.txt",
            "no wildcard here ...\n",
        );
        write(&root, "rust/app-cases/a.in/in.txt", "...\n");
        write(&root, "rust/app-cases/a.stdin", "...\n");
        let sources = Sources::read(&root).unwrap();
        let found = scan(&root, &sources);
        let fields: Vec<&str> = found.iter().map(|f| f.field.as_str()).collect();
        assert_eq!(fields, ["effects", "out/sub/f.txt", "stdout"], "{found:?}");
        assert!(
            found
                .iter()
                .all(|f| f.case == "cli:a" && f.unread.is_none())
        );
        assert!(found[2].id.starts_with("wildcard:cli:a#stdout@"));
        assert_eq!(found[2].id.len(), "wildcard:cli:a#stdout@".len() + 16);
    }

    #[test]
    fn an_inline_expected_output_counts_and_the_key_wins_over_the_file() {
        let root = scratch("inline");
        write(
            &root,
            "rust/app-cases/a.toml",
            "args = [\"run\"]\nstdout = \"a\\n...\\n\"\n",
        );
        write(&root, "rust/app-cases/a.stdout", "nothing special\n");
        let sources = Sources::read(&root).unwrap();
        let found = scan(&root, &sources);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].field, "stdout");
        // L'identifiant suit le contenu que `replay` compare: le texte de la clé.
        assert_eq!(
            found[0].id,
            Found::wildcard("cli:a", "stdout", b"a\n...\n").id
        );
    }

    #[test]
    fn a_recorded_case_reads_the_wildcard_only_where_the_recording_made_it() {
        // Dans un cas que `app record` a écrit, `replay` ne lit `...` comme un joker que dans les
        // champs de sa liste `wild`; ailleurs c'est le texte de l'original, comparé tel quel.
        let root = scratch("recorded");
        for name in ["hand", "rec"] {
            write(&root, &format!("rust/app-cases/{name}.toml"), CASE);
            write(&root, &format!("rust/app-cases/{name}.stdout"), "x\n...\n");
            write(&root, &format!("rust/app-cases/{name}.stderr"), "...\n");
            write(&root, &format!("rust/app-cases/{name}.out/a.txt"), "...\n");
            write(
                &root,
                &format!("rust/app-cases/{name}.out/sub/b.txt"),
                "...\n",
            );
        }
        let nested = app::file_field(&["sub", "b.txt"].iter().collect::<PathBuf>());
        let meta = serde_json::json!({
            "schema": "rust-anything-cases/1",
            "cases": {"rec": {"digest": "0", "wild": ["stderr", nested]}},
        });
        let meta_file = format!("rust/app-cases/{}", app::META_FILE);
        write(&root, &meta_file, &meta.to_string());
        let fields = |root: &Path| -> Vec<String> {
            let sources = Sources::read(root).unwrap();
            let mut fields: Vec<String> = scan(root, &sources)
                .iter()
                .map(|f| format!("{}#{}", f.case, f.field))
                .collect();
            fields.sort();
            fields
        };
        let everywhere = |name: &str| {
            ["out/a.txt", "out/sub/b.txt", "stderr", "stdout"].map(|f| format!("cli:{name}#{f}"))
        };
        let mut expected = everywhere("hand").to_vec();
        expected.extend(["cli:rec#out/sub/b.txt", "cli:rec#stderr"].map(String::from));
        assert_eq!(fields(&root), expected);

        // Une entrée sans champ `wild`: le cas ne lit aucun joker.
        write(
            &root,
            &meta_file,
            r#"{"cases":{"rec":{"digest":"0"},"hand":{"digest":"0","wild":[]}}}"#,
        );
        assert_eq!(fields(&root), Vec::<String>::new());

        // Un fichier d'entrées qui ne se lit pas ne retire rien de l'examen.
        write(&root, &meta_file, "{ not json");
        let mut all = everywhere("hand").to_vec();
        all.extend(everywhere("rec"));
        assert_eq!(fields(&root), all);
    }

    #[cfg(unix)]
    #[test]
    fn entries_behind_a_link_that_leaves_the_repository_exempt_nothing() {
        // `rust-anything.cases.json` lié hors du dépôt n'est pas ouvert: ses entrées ne retirent
        // aucun champ de l'examen.
        let root = scratch("recorded-link");
        let outside = scratch("recorded-link-outside");
        write(&root, "rust/app-cases/a.toml", CASE);
        write(&root, "rust/app-cases/a.stdout", "...\n");
        write(
            &outside,
            "cases.json",
            r#"{"cases":{"a":{"digest":"0","wild":[]}}}"#,
        );
        std::os::unix::fs::symlink(
            outside.join("cases.json"),
            root.join("rust/app-cases").join(app::META_FILE),
        )
        .unwrap();
        let sources = Sources::read(&root).unwrap();
        let found = scan(&root, &sources);
        assert!(
            found
                .iter()
                .any(|f| f.case == "cli:a" && f.field == "stdout" && f.unread.is_none()),
            "{found:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_written_file_whose_name_is_not_utf8_blocks_instead_of_being_skipped() {
        // `replay` lit ce fichier et y lirait le joker; son nom ne s'écrit pas dans un chemin en
        // texte, donc le dossier entier est un élément non ouvert.
        use std::os::unix::ffi::OsStrExt;
        let root = scratch("not-utf8");
        write(&root, "rust/app-cases/a.toml", CASE);
        write(&root, "rust/app-cases/a.out/ok.txt", "plain\n");
        let odd = std::ffi::OsStr::from_bytes(b"\xff.txt");
        // Un système de fichiers qui refuse ce nom (APFS) ne peut pas contenir le cas.
        if std::fs::write(root.join("rust/app-cases/a.out").join(odd), "...\n").is_err() {
            return;
        }
        let found = scan(&root, &Sources::read(&root).unwrap());
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].id, "wildcard:unread:rust/app-cases/a.out");
        assert!(found[0].unread.is_some());
    }

    #[test]
    fn binary_unordered_and_float_files_are_not_read_as_wildcards() {
        let root = scratch("exempt");
        write(
            &root,
            "rust/app-cases/rust-anything.json",
            r#"{"schema":"rust-anything/app@1","name":"app","run":["app"],"unordered":{"u":["stdout","file o.txt"]},"float_files":{"f.bin":"f64le"}}"#,
        );
        write(
            &root,
            "rust/app-cases/b.toml",
            "args = [\"x\"]\nbinary = true\n",
        );
        write(&root, "rust/app-cases/b.stdout", "...\n");
        write(&root, "rust/app-cases/b.stderr", "...\n");
        write(&root, "rust/app-cases/u.toml", CASE);
        write(&root, "rust/app-cases/u.stdout", "...\n");
        write(&root, "rust/app-cases/u.stderr", "...\n");
        write(&root, "rust/app-cases/u.out/o.txt", "...\n");
        write(&root, "rust/app-cases/u.out/f.bin", "...\n");
        let sources = Sources::read(&root).unwrap();
        assert!(sources.config.is_some(), "the configuration must read");
        let found = scan(&root, &sources);
        let got: Vec<(String, String)> = found
            .iter()
            .map(|f| (f.case.clone(), f.field.clone()))
            .collect();
        // `b` est binaire: ses flux sont des octets, mais ses fichiers `.out` ne le seraient pas
        // (il n'en a pas ici). `u` garde son stderr; son stdout et `o.txt` sont sans ordre et
        // `f.bin` est un fichier de flottants.
        assert_eq!(
            got,
            [("cli:u".to_string(), "stderr".to_string())],
            "{found:?}"
        );
    }

    #[test]
    fn a_file_that_is_not_utf8_is_compared_as_bytes() {
        let root = scratch("bytes");
        write(&root, "rust/app-cases/a.toml", CASE);
        std::fs::write(root.join("rust/app-cases/a.stdout"), b"\xff\xfe\n...\n").unwrap();
        let sources = Sources::read(&root).unwrap();
        assert!(scan(&root, &sources).is_empty());
    }

    #[test]
    fn http_bodies_and_effects_are_read_and_a_binary_body_is_not() {
        let root = scratch("http");
        let req = "[request]\nmethod = \"GET\"\npath = \"/a\"\n[response]\nstatus = 200\n";
        write(&root, "rust/app-cases/http/a.toml", req);
        write(&root, "rust/app-cases/http/a.body", "x\n...\n");
        write(&root, "rust/app-cases/http/a.effects", "...\n");
        write(
            &root,
            "rust/app-cases/http/b.toml",
            &format!("{req}binary = true\n"),
        );
        write(&root, "rust/app-cases/http/b.body", "...\n");
        write(&root, "rust/app-cases/http/b.effects", "plain\n");
        let sources = Sources::read(&root).unwrap();
        let found = scan(&root, &sources);
        let got: Vec<(&str, &str)> = found
            .iter()
            .map(|f| (f.case.as_str(), f.field.as_str()))
            .collect();
        assert_eq!(
            got,
            [("http:a", "body"), ("http:a", "effects")],
            "{found:?}"
        );
    }

    #[test]
    fn effects_written_in_the_case_toml_are_swept_and_the_key_wins_over_the_file() {
        // Reproduction du constat: `replay` lit `effects` dans le `.toml` du cas, et n'ouvre pas
        // le fichier voisin quand la clé existe.
        let root = scratch("effects-key");
        write(
            &root,
            "rust/app-cases/c1.toml",
            "args = [\"build\"]\neffects = \"a\\n...\\nb\\n\"\n",
        );
        let sources = Sources::read(&root).unwrap();
        let found = scan(&root, &sources);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].field, "effects");
        assert_eq!(
            found[0].id,
            Found::wildcard("cli:c1", "effects", b"a\n...\nb\n").id
        );
        // La clé avec joker et un fichier sans joker: `replay` lit la clé.
        write(&root, "rust/app-cases/c1.effects", "plain\n");
        let found = scan(&root, &Sources::read(&root).unwrap());
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].field, "effects");
        // La clé sans joker et un fichier avec joker: `replay` ne lit pas le fichier.
        write(
            &root,
            "rust/app-cases/c1.toml",
            "args = [\"build\"]\neffects = \"plain\\n\"\n",
        );
        write(&root, "rust/app-cases/c1.effects", "a\n...\nb\n");
        let found = scan(&root, &Sources::read(&root).unwrap());
        assert!(found.is_empty(), "{found:?}");
    }

    #[test]
    fn every_field_replay_compares_with_the_wildcard_is_swept() {
        // Les listes partagées (`app::CLI_TEXT_FIELDS`, `http::HTTP_TEXT_FIELDS`) sont ce que
        // `replay` compare: un champ qui y est ajouté sans que le balayage le lise échoue ici.
        for field in app::CLI_TEXT_FIELDS {
            let inline = scratch(&format!("every-cli-key-{field}"));
            write(
                &inline,
                "rust/app-cases/a.toml",
                &format!("args = [\"x\"]\n{field} = \"l\\n...\\n\"\n"),
            );
            let found = scan(&inline, &Sources::read(&inline).unwrap());
            let got: Vec<&str> = found.iter().map(|f| f.field.as_str()).collect();
            assert_eq!(got, [field], "the key `{field}` of a CLI case: {found:?}");

            let file = scratch(&format!("every-cli-file-{field}"));
            write(&file, "rust/app-cases/a.toml", CASE);
            write(&file, &format!("rust/app-cases/a.{field}"), "l\n...\n");
            let found = scan(&file, &Sources::read(&file).unwrap());
            let got: Vec<&str> = found.iter().map(|f| f.field.as_str()).collect();
            assert_eq!(got, [field], "the file `{field}` of a CLI case: {found:?}");
        }
        let req = "[request]\nmethod = \"GET\"\npath = \"/a\"\n[response]\nstatus = 200\n";
        for (field, _) in http::HTTP_TEXT_FIELDS {
            let root = scratch(&format!("every-http-{field}"));
            write(&root, "rust/app-cases/http/a.toml", req);
            write(
                &root,
                &format!("rust/app-cases/http/{}", http::expected_file("a", field)),
                "l\n...\n",
            );
            let found = scan(&root, &Sources::read(&root).unwrap());
            let got: Vec<&str> = found.iter().map(|f| f.field.as_str()).collect();
            assert_eq!(
                got,
                [field],
                "the file of `{field}` of an HTTP case: {found:?}"
            );
        }
    }

    #[test]
    fn an_out_that_replay_does_not_read_does_not_block_and_a_link_out_still_does() {
        let root = scratch("out-kinds");
        write(&root, "rust/app-cases/a.toml", CASE);
        // Un fichier ordinaire à la place du dossier: `replay` l'ignore.
        write(&root, "rust/app-cases/a.out", "...\n");
        let found = scan(&root, &Sources::read(&root).unwrap());
        assert!(found.is_empty(), "{found:?}");
    }

    #[cfg(unix)]
    #[test]
    fn an_out_link_to_a_file_inside_is_ignored_to_a_folder_inside_is_read_and_outside_is_refused() {
        let root = scratch("out-links");
        write(&root, "rust/app-cases/a.toml", CASE);
        write(&root, "rust/app-cases/target.txt", "...\n");
        std::os::unix::fs::symlink(
            root.join("rust/app-cases/target.txt"),
            root.join("rust/app-cases/a.out"),
        )
        .unwrap();
        let found = scan(&root, &Sources::read(&root).unwrap());
        assert!(found.is_empty(), "a link to a file: {found:?}");

        // Un lien cassé: `replay` ne trouve pas de dossier.
        std::fs::remove_file(root.join("rust/app-cases/a.out")).unwrap();
        std::os::unix::fs::symlink(root.join("nowhere"), root.join("rust/app-cases/a.out"))
            .unwrap();
        let found = scan(&root, &Sources::read(&root).unwrap());
        assert!(found.is_empty(), "a broken link: {found:?}");

        // Un lien vers un dossier du dépôt: `replay` le lit.
        std::fs::remove_file(root.join("rust/app-cases/a.out")).unwrap();
        write(&root, "rust/elsewhere/f.txt", "x\n...\n");
        std::os::unix::fs::symlink(
            root.join("rust/elsewhere"),
            root.join("rust/app-cases/a.out"),
        )
        .unwrap();
        let found = scan(&root, &Sources::read(&root).unwrap());
        let got: Vec<&str> = found.iter().map(|f| f.field.as_str()).collect();
        assert_eq!(got, ["out/f.txt"], "{found:?}");

        // Un lien vers un dossier ou un fichier hors du dépôt: refusé, jamais lu.
        let outside = scratch("out-links-outside");
        write(&outside, "f.txt", "...\n");
        for target in [outside.clone(), outside.join("f.txt")] {
            std::fs::remove_file(root.join("rust/app-cases/a.out")).unwrap();
            std::os::unix::fs::symlink(&target, root.join("rust/app-cases/a.out")).unwrap();
            let found = scan(&root, &Sources::read(&root).unwrap());
            assert_eq!(found.len(), 1, "{target:?}: {found:?}");
            assert_eq!(found[0].id, "wildcard:unread:rust/app-cases/a.out");
            assert_eq!(
                found[0].unread.as_deref(),
                Some("a link that leaves the repository")
            );
        }
    }

    #[test]
    fn the_identifier_follows_the_content() {
        let a = Found::wildcard("cli:a", "stdout", b"x\n...\n");
        let b = Found::wildcard("cli:a", "stdout", b"x\n...\nmore\n");
        assert_ne!(a.id, b.id);
        assert_eq!(a.id, Found::wildcard("cli:a", "stdout", b"x\n...\n").id);
    }

    #[cfg(unix)]
    #[test]
    fn an_expected_file_that_is_a_link_out_of_the_repository_is_an_unread_item() {
        let root = scratch("link");
        let outside = scratch("link-outside");
        write(&outside, "secret.txt", "...\n");
        write(&root, "rust/app-cases/a.toml", CASE);
        std::os::unix::fs::symlink(
            outside.join("secret.txt"),
            root.join("rust/app-cases/a.stdout"),
        )
        .unwrap();
        let sources = Sources::read(&root).unwrap();
        let found = scan(&root, &sources);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].id, "wildcard:unread:rust/app-cases/a.stdout");
        assert_eq!(
            found[0].unread.as_deref(),
            Some("a link that leaves the repository")
        );
    }
}
