//! `obligations fallbacks`: le journal que le front door écrit, classé entrée par entrée, rangé par
//! `--write`, et ce que le fichier rangé bloque dans `standing` et dans `lift`.
//!
//! Chaque test monte un petit dépôt dans un dossier temporaire, copié d'un fixture `obligations-*`,
//! avec l'état du front door écrit à la main (le genre de l'application) et des cas enregistrés à
//! la main: les règles se testent sans le front door ni les enregistreurs. Le front door réel est
//! dans `obligations_fallbacks_door.rs`.

mod common;

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use rust_anything::obligations::standing::{
    ADR_FILE, FALLBACKS_FILE, FALLBACKS_SCHEMA, FallbacksOptions, FallbacksReport, lift_blockers,
    run_fallbacks, standing, standing_text, waive,
};
use serde_json::{Value, json};

const CLI: &str = env!("CARGO_BIN_EXE_rust-anything");

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let dest = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &dest);
        } else {
            std::fs::copy(entry.path(), &dest).unwrap();
        }
    }
}

fn scratch(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rust-anything-fallbacks-it-{}-{tag}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn put(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn get(root: &Path, rel: &str) -> String {
    std::fs::read_to_string(root.join(rel)).unwrap()
}

/// Une copie du fixture `obligations-<nom>`, avec l'état du front door du genre `kind`.
fn repo(name: &str, kind: &str, tag: &str) -> PathBuf {
    let root = scratch(tag);
    copy_dir(&fixture(&format!("obligations-{name}")), &root);
    put(
        &root,
        "rust/app/rust-anything.json",
        &format!("{{\"schema\":\"t\",\"name\":\"t\",\"commands\":[],\"kind\":\"{kind}\"}}"),
    );
    root
}

fn cli_repo(tag: &str) -> PathBuf {
    repo("ts-cli", "cli", tag)
}

fn http_repo(tag: &str) -> PathBuf {
    let root = repo("ts-server", "http", tag);
    // Des routes toutes littérales: la famille des routes est lue en entier, ce que le fixture
    // (un préfixe pris dans l'environnement) ne permet pas.
    put(
        &root,
        "src/server.ts",
        "import express from \"express\";

const app = express();

app.get(\"/health\", (_req, res) => res.send(\"ok\"));
app.get(\"/users/:id\", getUser);
app.post(\"/users\", createUser);

function getUser(_req: unknown, res: { send(s: string): void }) {
  res.send(\"user\");
}
function createUser(_req: unknown, res: { send(s: string): void }) {
  res.send(\"created\");
}

app.listen(3000);
",
    );
    root
}

/// Un cas CLI enregistré, tel que `app record` l'écrit (sortie 0).
fn cli_case(root: &Path, name: &str, args: &[&str]) {
    let list: Vec<String> = args
        .iter()
        .map(|a| serde_json::to_string(a).unwrap())
        .collect();
    put(
        root,
        &format!("rust/app-cases/{name}.toml"),
        &format!("args = [{}]\n", list.join(", ")),
    );
}

/// Un cas HTTP enregistré, tel que `app record --http` l'écrit.
fn http_case(root: &Path, name: &str, method: &str, path: &str, status: u16) {
    put(
        root,
        &format!("rust/app-cases/http/{name}.toml"),
        &format!(
            "[request]\nmethod = {}\npath = {}\n\n[response]\nstatus = {status}\n",
            serde_json::to_string(method).unwrap(),
            serde_json::to_string(path).unwrap()
        ),
    );
}

/// FNV-1a 64, écrit ici une seconde fois: le test ne dépend pas de la fonction qu'il juge.
fn fnv(bytes: &[u8]) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{h:016x}")
}

fn cli_line(args: &[&str], status: u16, stdin: Option<&[u8]>) -> String {
    let mut v = json!({"v": 1, "kind": "cli", "args": args, "status": status});
    if let Some(bytes) = stdin {
        v["stdin_bytes"] = json!(bytes.len());
        v["stdin_fnv"] = json!(fnv(bytes));
    }
    v.to_string()
}

fn http_line(method: &str, path: &str, status: Option<u16>, body: Option<&[u8]>) -> String {
    let mut v = json!({"v": 1, "kind": "http", "method": method, "path": path});
    if let Some(s) = status {
        v["status"] = json!(s);
    }
    if let Some(bytes) = body {
        v["body_bytes"] = json!(bytes.len());
        v["body_fnv"] = json!(fnv(bytes));
    }
    v.to_string()
}

fn journal(root: &Path, name: &str, lines: &[String]) -> PathBuf {
    let path = root.join(name);
    std::fs::write(&path, lines.join("\n") + "\n").unwrap();
    path
}

fn fallbacks(
    root: &Path,
    journals: &[PathBuf],
    write: bool,
    inputs: Option<&Path>,
) -> anyhow::Result<FallbacksReport> {
    run_fallbacks(&FallbacksOptions {
        repo: root,
        journals,
        write,
        inputs,
    })
}

fn report(root: &Path, journals: &[PathBuf]) -> FallbacksReport {
    fallbacks(root, journals, false, None).unwrap()
}

/// Lève tout ce qui n'a pas de cas et atteste chaque famille: le dépôt est décidé, sauf les
/// fallbacks qu'on ajoute ensuite.
fn decide(root: &Path) {
    common::decide_obligations(root);
}

fn run(args: &[&str]) -> Output {
    Command::new(CLI).args(args).output().unwrap()
}

fn out(o: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

fn err(r: anyhow::Result<FallbacksReport>) -> String {
    format!("{:#}", r.expect_err("the command should have refused"))
}

fn ids(items: &[rust_anything::obligations::standing::FallbackItem]) -> Vec<String> {
    items.iter().map(|i| i.id.clone()).collect()
}

fn stored_lines(root: &Path) -> Vec<Value> {
    get(root, FALLBACKS_FILE)
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

// ---------------------------------------------------------------------------------------------
// Le journal est lu strictement.

#[test]
fn every_fault_of_every_journal_is_listed_at_once_and_nothing_is_applied() {
    let root = cli_repo("faults");
    let bad = journal(
        &root,
        "bad.jsonl",
        &[
            cli_line(&["build"], 0, None),
            "{\"v\":2,\"kind\":\"cli\",\"args\":[],\"status\":0}".to_string(),
            "not json".to_string(),
            "{\"v\":1,\"kind\":\"cli\",\"args\":[\"a\"],\"status\":0,\"extra\":1}".to_string(),
            "{\"v\":1,\"kind\":\"cli\",\"args\":[\"a\"],\"stdin_bytes\":3,\"stdin_fnv\":\"ABCDEF0123456789\",\"status\":0}".to_string(),
            "{\"v\":1,\"kind\":\"cli\",\"args\":[\"a\"],\"stdin_bytes\":3,\"stdin_fnv\":\"abc\",\"status\":0}".to_string(),
            http_line("GET", "/a", Some(200), None),
            "{\"v\":1,\"kind\":\"mystery\"}".to_string(),
        ],
    );
    let worse = journal(
        &root,
        "worse.jsonl",
        &[
            cli_line(&["serve", "x"], 0, None),
            "{\"v\":1,\"kind\":\"cli\",\"status\":0}".to_string(),
        ],
    );
    let inputs = root.join("inputs.jsonl");
    let message = err(fallbacks(
        &root,
        &[bad.clone(), worse.clone()],
        true,
        Some(&inputs),
    ));
    assert!(
        message.contains("invalid journal, nothing was applied"),
        "{message}"
    );
    for line in [2, 3, 4, 5, 6, 7, 8] {
        assert!(
            message.contains(&format!("{}:{line}", bad.display())),
            "line {line} of bad.jsonl: {message}"
        );
    }
    assert!(
        !message.contains(&format!("{}:1:", bad.display())),
        "line 1 is good: {message}"
    );
    assert!(
        message.contains(&format!("{}:2", worse.display())),
        "the second journal is read too: {message}"
    );
    assert!(!root.join(FALLBACKS_FILE).exists(), "no store");
    assert!(!inputs.exists(), "no inputs");
}

#[test]
fn a_journal_that_is_not_a_regular_file_or_too_big_or_missing_is_refused() {
    let root = cli_repo("refused-files");
    let good = journal(&root, "good.jsonl", &[cli_line(&["build"], 0, None)]);
    let dir = root.join("a-folder");
    std::fs::create_dir_all(&dir).unwrap();
    let message = err(fallbacks(&root, &[good.clone(), dir.clone()], false, None));
    assert!(message.contains("not a regular file"), "{message}");
    let message = err(fallbacks(&root, &[root.join("absent.jsonl")], false, None));
    assert!(message.contains("absent.jsonl"), "{message}");
    // Plus de 16 MiB: pas lu, sans le lire.
    let big = root.join("big.jsonl");
    let file = std::fs::File::create(&big).unwrap();
    file.set_len(17 * 1024 * 1024).unwrap();
    drop(file);
    let message = err(fallbacks(&root, &[big], false, None));
    assert!(message.contains("16 MiB"), "{message}");
    // Sans journal: rien à lire.
    let message = err(fallbacks(&root, &[], false, None));
    assert!(message.contains("nothing to read"), "{message}");
    // Un journal qui n'est pas du texte.
    let binary = root.join("binary.jsonl");
    std::fs::write(&binary, [0xff, 0xfe, b'\n']).unwrap();
    let message = err(fallbacks(&root, &[binary], false, None));
    assert!(message.contains("not UTF-8"), "{message}");
}

#[test]
fn a_line_of_the_other_kind_and_a_library_are_refused() {
    let root = cli_repo("kind");
    let j = journal(&root, "j.jsonl", &[http_line("GET", "/a", Some(200), None)]);
    let message = err(fallbacks(&root, &[j], false, None));
    assert!(
        message.contains("a `http` line, but this is a CLI application"),
        "{message}"
    );

    let lib = repo("ts-cli", "library", "kind-lib");
    let j = journal(&lib, "j.jsonl", &[cli_line(&["a"], 0, None)]);
    let message = err(fallbacks(&lib, &[j], false, None));
    assert!(message.contains("library"), "{message}");

    // Sans front door: rien à lire.
    let none = scratch("kind-none");
    copy_dir(&fixture("obligations-ts-cli"), &none);
    let j = journal(&none, "j.jsonl", &[cli_line(&["a"], 0, None)]);
    let message = err(fallbacks(&none, &[j], false, None));
    assert!(message.contains("front-door"), "{message}");
}

#[test]
fn a_journal_that_reached_its_bound_and_the_skipped_lines_are_warned_about() {
    let root = cli_repo("warn");
    // Un journal d'un mégaoctet de lignes valides, puis une ligne sautée.
    let line = cli_line(&["build", "--out", "d"], 0, None);
    let mut text = String::new();
    while text.len() < 1024 * 1024 {
        text.push_str(&line);
        text.push('\n');
    }
    text.push_str("{\"v\":1,\"kind\":\"skipped\",\"bytes\":70000,\"fnv\":\"af63dc4c8601ec8c\"}\n");
    let path = root.join("big.jsonl");
    std::fs::write(&path, &text).unwrap();
    let r = report(&root, &[path]);
    assert_eq!(r.distinct, 3, "{r:#?}");
    assert_eq!(r.skipped, 1);
    assert!(r.lines > 1000, "{}", r.lines);
    assert!(
        r.warnings.iter().any(|w| w.contains("reached 1 MiB")),
        "{:?}",
        r.warnings
    );
    assert!(
        r.warnings
            .iter()
            .any(|w| w.contains("too long to be written")),
        "{:?}",
        r.warnings
    );
}

// ---------------------------------------------------------------------------------------------
// Le tri.

/// Un dépôt CLI avec un cas enregistré et un journal qui a une entrée de chaque classe.
fn sorted_cli(tag: &str) -> (PathBuf, PathBuf) {
    let root = cli_repo(tag);
    cli_case(&root, "c-serve", &["serve", "dir"]);
    let j = journal(
        &root,
        "j.jsonl",
        &[
            cli_line(&["serve", "dir"], 0, None),        // déjà enregistrée
            cli_line(&["build", "--out", "d"], 0, None), // expliquée, et couvre une obligation
            cli_line(&["nope"], 0, None),                // hors du registre
            cli_line(&["build", "--bogus"], 2, None),    // refusée par l'original
            cli_line(&["nope"], 0, None),                // la même, deux fois
        ],
    );
    (root, j)
}

#[test]
fn each_entry_is_sorted_refusal_first_and_the_same_line_twice_counts_once() {
    let (root, j) = sorted_cli("classes");
    let r = report(&root, &[j]);
    assert_eq!(r.schema, FALLBACKS_SCHEMA);
    assert_eq!(r.kind, "cli");
    assert_eq!((r.lines, r.distinct), (5, 4), "{r:#?}");
    assert_eq!(r.refused, 1, "{r:#?}");
    assert_eq!(r.recorded, 1, "{r:#?}");
    assert_eq!(r.outside.len(), 1, "{r:#?}");
    assert_eq!(r.outside[0].entry, "nope");
    assert!(
        r.outside[0].id.starts_with("fallback:cli#"),
        "{}",
        r.outside[0].id
    );
    assert_eq!(r.outside[0].id.len(), "fallback:cli#".len() + 16);
    // `build --out d` est lue par le registre et fait passer `build` à `matched`.
    assert_eq!(r.candidates.len() + r.explained, 1, "{r:#?}");
    assert_eq!(r.candidates.len(), 1, "{r:#?}");
    assert!(
        r.candidates[0].covers.iter().any(|c| c.contains("build")),
        "{:?}",
        r.candidates[0]
    );
    // Rien n'a été écrit sans demande.
    assert!(!root.join(FALLBACKS_FILE).exists());
}

#[test]
fn an_entry_the_original_refused_is_counted_and_never_blocks_or_is_stored() {
    let root = cli_repo("refused");
    let j = journal(
        &root,
        "j.jsonl",
        &[
            cli_line(&["nope"], 1, None),
            cli_line(&["nope2"], 127, None),
        ],
    );
    let r = fallbacks(&root, &[j], true, None).unwrap();
    assert_eq!(
        (r.refused, r.outside.len(), r.recorded),
        (2, 0, 0),
        "{r:#?}"
    );
    assert!(!root.join(FALLBACKS_FILE).exists(), "nothing to store");
    assert_eq!(r.stored.as_ref().map(|s| (s.total, s.added)), Some((0, 0)));
    decide(&root);
    assert!(!standing(&root).unwrap().blocks());
}

#[test]
fn an_entry_with_a_stdin_is_recorded_only_by_a_case_with_the_same_stdin() {
    let root = cli_repo("stdin");
    cli_case(&root, "c-fmt", &["build"]);
    put(&root, "rust/app-cases/c-fmt.stdin", "hello\n");
    let same = cli_line(&["build"], 0, Some(b"hello\n"));
    let other = cli_line(&["build"], 0, Some(b"different\n"));
    let r = report(&root, &[journal(&root, "a.jsonl", &[same])]);
    assert_eq!(
        (r.recorded, r.outside.len(), r.candidates.len()),
        (1, 0, 0),
        "{r:#?}"
    );
    // Un autre stdin: pas enregistrée. Les arguments sont ceux d'une commande que le registre
    // lit, donc expliquée (et non dehors): c'est le stdin qui sépare les deux.
    let r = report(&root, &[journal(&root, "b.jsonl", &[other])]);
    assert_eq!(r.recorded, 0, "{r:#?}");
    assert_eq!(
        r.outside.len() + r.candidates.len() + r.explained,
        1,
        "{r:#?}"
    );
    // Un stdin vide n'est pas le stdin de `hello`.
    let empty = cli_line(&["build"], 0, Some(b""));
    let r = report(&root, &[journal(&root, "c.jsonl", &[empty])]);
    assert_eq!(r.recorded, 0, "{r:#?}");
}

#[test]
fn a_lossy_entry_is_never_recorded_and_can_only_be_waived() {
    let root = cli_repo("lossy");
    cli_case(&root, "c-nope", &["nope"]);
    // Les arguments de la ligne sont ceux d'un cas enregistré, mais `lossy` dit qu'ils ne sont
    // pas ce qui a tourné.
    let line = "{\"v\":1,\"kind\":\"cli\",\"args\":[\"nope\"],\"lossy\":true,\"status\":0}";
    let j = journal(&root, "j.jsonl", &[line.to_string()]);
    let r = report(&root, std::slice::from_ref(&j));
    assert_eq!((r.recorded, r.outside.len()), (0, 1), "{r:#?}");
    assert!(r.outside[0].lossy);
    assert!(
        r.outside[0].note.contains("not UTF-8"),
        "{}",
        r.outside[0].note
    );

    // `--inputs` ne l'écrit pas, et dit pourquoi.
    let inputs = root.join("inputs.jsonl");
    let r = fallbacks(&root, &[j], true, Some(&inputs)).unwrap();
    let i = r.inputs.expect("inputs report");
    assert_eq!(i.written, 0);
    assert_eq!(i.not_written.len(), 1, "{i:#?}");
    assert!(i.not_written[0].why.contains("not UTF-8"));
    assert!(!inputs.exists(), "nothing to write");

    // Rangée, elle bloque malgré le cas, et seule une levée la fait passer.
    decide(&root);
    // `decide` lève aussi les fallbacks: on regarde avant.
    let root2 = cli_repo("lossy-2");
    cli_case(&root2, "c-nope", &["nope"]);
    put(&root2, FALLBACKS_FILE, &format!("{line}\n"));
    let before = standing(&root2).unwrap();
    assert_eq!(before.blocking.fallbacks.len(), 1, "{before:#?}");
    assert!(before.blocking.fallbacks[0].why.contains("not UTF-8"));
    let id = before.blocking.fallbacks[0].id.clone();
    waive(&root2, std::slice::from_ref(&id), "the byte is a fixture's").unwrap();
    let after = standing(&root2).unwrap();
    assert!(after.blocking.fallbacks.is_empty(), "{after:#?}");
    assert!(after.waived.iter().any(|w| w.id == id), "{after:#?}");
}

#[test]
fn an_http_request_is_sorted_by_method_path_and_body() {
    let root = http_repo("http-classes");
    http_case(&root, "h-health", "GET", "/health", 200);
    let j = journal(
        &root,
        "j.jsonl",
        &[
            http_line("GET", "/health", Some(200), None), // enregistrée
            http_line("POST", "/users", Some(201), Some(b"{\"n\":1}")), // expliquée
            http_line("GET", "/users/7", Some(200), None), // expliquée
            http_line("GET", "/nothing/here", Some(200), None), // hors du registre
            http_line("GET", "/users/9", Some(404), None), // refusée
            http_line("GET", "/slow", None, None),        // l'original n'a pas répondu
        ],
    );
    let r = report(&root, &[j]);
    assert_eq!(r.kind, "http");
    assert_eq!(r.distinct, 6, "{r:#?}");
    assert_eq!(r.recorded, 1, "{r:#?}");
    assert_eq!(r.refused, 2, "{r:#?}");
    assert_eq!(r.outside.len(), 1, "{r:#?}");
    assert_eq!(r.outside[0].entry, "GET /nothing/here");
    assert!(r.outside[0].id.starts_with("fallback:http#"));
    assert_eq!(r.candidates.len() + r.explained, 2, "{r:#?}");

    // Le même chemin avec un corps que le cas n'a pas n'est pas enregistré.
    let j = journal(
        &root,
        "j2.jsonl",
        &[http_line("GET", "/health", Some(200), Some(b"x"))],
    );
    let r = report(&root, &[j]);
    assert_eq!(r.recorded, 0, "{r:#?}");
}

// ---------------------------------------------------------------------------------------------
// `--write`.

#[test]
fn write_merges_sorts_and_dedupes_the_entries_outside_the_registry() {
    let root = cli_repo("write");
    let a = journal(
        &root,
        "a.jsonl",
        &[
            cli_line(&["zeta"], 0, None),
            cli_line(&["alpha"], 0, None),
            cli_line(&["build", "--out", "d"], 0, None),
            cli_line(&["refused"], 3, None),
        ],
    );
    // Sans `--write`, rien.
    let r = fallbacks(&root, std::slice::from_ref(&a), false, None).unwrap();
    assert!(r.stored.is_none());
    assert!(!root.join(FALLBACKS_FILE).exists());

    let r = fallbacks(&root, std::slice::from_ref(&a), true, None).unwrap();
    let s = r.stored.expect("stored");
    assert_eq!((s.added, s.total), (2, 2), "{s:?}");
    assert_eq!(s.path, FALLBACKS_FILE);
    let lines = stored_lines(&root);
    assert_eq!(lines.len(), 2);
    let order: Vec<String> = get(&root, FALLBACKS_FILE)
        .lines()
        .map(str::to_string)
        .collect();
    let mut sorted = order.clone();
    sorted.sort();
    assert_eq!(order, sorted, "the file is sorted");
    // Seule l'identité et le statut: pas de chemin de journal, pas de date.
    for l in &lines {
        let keys: Vec<&String> = l.as_object().unwrap().keys().collect();
        assert!(
            keys.iter()
                .all(|k| ["v", "kind", "args", "status"].contains(&k.as_str())),
            "{l}"
        );
    }

    // Une seconde fois, avec un journal qui répète une entrée et en apporte une: fusion.
    let b = journal(
        &root,
        "b.jsonl",
        &[
            cli_line(&["alpha"], 0, None),
            cli_line(&["middle"], 0, None),
        ],
    );
    let r = fallbacks(&root, std::slice::from_ref(&b), true, None).unwrap();
    let s = r.stored.expect("stored");
    assert_eq!((s.added, s.total), (1, 3), "{s:?}");
    let args: Vec<String> = stored_lines(&root)
        .iter()
        .map(|l| l["args"][0].as_str().unwrap().to_string())
        .collect();
    assert_eq!(args.len(), 3);
    assert!(args.contains(&"alpha".to_string()) && args.contains(&"middle".to_string()));

    // Une troisième fois: rien de neuf, le fichier n'est pas réécrit.
    let before = get(&root, FALLBACKS_FILE);
    let r = fallbacks(&root, &[a, b], true, None).unwrap();
    assert_eq!(r.stored.map(|s| (s.added, s.total)), Some((0, 3)));
    assert_eq!(get(&root, FALLBACKS_FILE), before);
    // Aucun fichier temporaire ne reste à côté.
    let names: Vec<String> = std::fs::read_dir(root.join("rust"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert!(
        names
            .iter()
            .all(|n| !n.contains(".tmp") && !n.contains("tmp-")),
        "{names:?}"
    );
}

#[test]
fn the_text_report_says_to_review_the_stored_file_before_committing() {
    let root = cli_repo("text");
    let j = journal(&root, "j.jsonl", &[cli_line(&["nope"], 0, None)]);
    let r = fallbacks(&root, std::slice::from_ref(&j), false, None).unwrap();
    let text = rust_anything::obligations::standing::fallbacks_text(&r);
    assert!(text.contains("outside the registry: 1"), "{text}");
    assert!(text.contains("--write"), "{text}");
    let r = fallbacks(&root, &[j], true, None).unwrap();
    let text = rust_anything::obligations::standing::fallbacks_text(&r);
    assert!(text.contains("review them before committing"), "{text}");
    assert!(text.contains(FALLBACKS_FILE), "{text}");
}

#[cfg(unix)]
#[test]
fn write_refuses_a_stored_file_that_is_a_link_going_outside_the_repository() {
    use std::os::unix::fs::symlink;
    let root = cli_repo("link");
    let outside = scratch("link-outside");
    let target = outside.join("elsewhere.jsonl");
    std::fs::write(&target, "").unwrap();
    std::fs::create_dir_all(root.join("rust")).unwrap();
    symlink(&target, root.join(FALLBACKS_FILE)).unwrap();
    let j = journal(&root, "j.jsonl", &[cli_line(&["nope"], 0, None)]);
    let message = err(fallbacks(&root, std::slice::from_ref(&j), true, None));
    assert!(message.contains(FALLBACKS_FILE), "{message}");
    assert_eq!(
        std::fs::read_to_string(&target).unwrap(),
        "",
        "nothing went through the link"
    );

    // Un dossier `rust/` qui est un lien: pareil.
    let root = cli_repo("link-dir");
    let real = scratch("link-dir-real");
    std::fs::create_dir_all(real.join("app")).unwrap();
    std::fs::copy(
        root.join("rust/app/rust-anything.json"),
        real.join("app/rust-anything.json"),
    )
    .unwrap();
    std::fs::remove_dir_all(root.join("rust")).unwrap();
    symlink(&real, root.join("rust")).unwrap();
    let j = journal(&root, "j.jsonl", &[cli_line(&["nope"], 0, None)]);
    let _ = fallbacks(&root, &[j], true, None);
    assert!(
        !real.join("obligations-fallbacks.jsonl").exists(),
        "nothing was written through the linked folder"
    );
}

// ---------------------------------------------------------------------------------------------
// `--inputs`.

#[test]
fn inputs_are_the_lines_app_record_reads_and_a_stdin_is_listed_to_be_added_by_hand() {
    let root = cli_repo("inputs");
    let j = journal(
        &root,
        "j.jsonl",
        &[
            cli_line(&["nope", "say \"hi\""], 0, None),
            cli_line(&["build", "--out", "d"], 0, None),
            cli_line(&["words"], 0, Some(b"twelve bytes")),
            cli_line(&["empty"], 0, Some(b"")),
            cli_line(&["refused"], 1, None),
        ],
    );
    let inputs = root.join("out").join("inputs.jsonl");
    std::fs::create_dir_all(inputs.parent().unwrap()).unwrap();
    let r = fallbacks(&root, &[j], false, Some(&inputs)).unwrap();
    let i = r.inputs.clone().expect("inputs report");
    // `nope`, `words`, `empty` (hors du registre) et `build --out d` (couvre une obligation).
    assert_eq!(i.written, 4, "{i:#?}");
    assert_eq!(i.by_hand.len(), 1, "{i:#?}");
    assert!(
        i.by_hand[0]
            .todo
            .contains("add its stdin (12 bytes) by hand"),
        "{i:#?}"
    );
    let text = std::fs::read_to_string(&inputs).unwrap();
    let lines: Vec<Value> = text
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines.len(), 4);
    for l in &lines {
        let name = l["name"].as_str().unwrap();
        assert!(
            name.starts_with("fallback-")
                && name["fallback-".len()..].len() == 16
                && name["fallback-".len()..]
                    .chars()
                    .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()),
            "{name}"
        );
        assert!(l["args"].is_array());
        assert!(l.get("stdin").is_none(), "no stdin is invented: {l}");
    }
    assert!(
        lines
            .iter()
            .any(|l| l["args"] == json!(["nope", "say \"hi\""])),
        "{text}"
    );
    // Le nom est l'empreinte de l'identifiant.
    let outside = &r
        .outside
        .iter()
        .find(|o| o.entry.starts_with("nope"))
        .unwrap()
        .id;
    let digest = outside.rsplit('#').next().unwrap();
    assert!(
        lines
            .iter()
            .any(|l| l["name"] == format!("fallback-{digest}")),
        "{outside}: {text}"
    );
    // Ce que `app record` ne lit pas n'y est pas: la ligne refusée par l'original.
    assert!(!text.contains("refused"), "{text}");
    let message = rust_anything::obligations::standing::fallbacks_text(&r);
    assert!(message.contains("app record --inputs"), "{message}");
    assert!(
        message.contains("add its stdin (12 bytes) by hand"),
        "{message}"
    );
}

#[test]
fn http_inputs_hold_the_method_and_the_path_and_a_body_is_listed_by_hand() {
    let root = http_repo("inputs-http");
    let j = journal(
        &root,
        "j.jsonl",
        &[
            http_line("GET", "/nothing/here?x=1", Some(200), None),
            http_line("POST", "/users", Some(201), Some(b"{\"n\":1}")),
        ],
    );
    let inputs = root.join("inputs.jsonl");
    let r = fallbacks(&root, &[j], false, Some(&inputs)).unwrap();
    let i = r.inputs.expect("inputs report");
    assert_eq!(i.written, 2, "{i:#?}");
    assert_eq!(i.by_hand.len(), 1, "{i:#?}");
    assert!(
        i.by_hand[0].todo.contains("add its body (7 bytes) by hand"),
        "{i:#?}"
    );
    let lines: Vec<Value> = std::fs::read_to_string(&inputs)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert!(
        lines
            .iter()
            .any(|l| l["method"] == "GET" && l["path"] == "/nothing/here?x=1")
    );
    assert!(
        lines
            .iter()
            .any(|l| l["method"] == "POST" && l["path"] == "/users")
    );
    assert!(lines.iter().all(|l| l.get("body").is_none()), "{lines:?}");
}

// ---------------------------------------------------------------------------------------------
// Ce que le fichier rangé bloque.

/// Un dépôt décidé, où `--write` range `nope` (hors du registre) et `build --out d` n'est rien.
fn blocked(tag: &str) -> (PathBuf, String) {
    let root = cli_repo(tag);
    decide(&root);
    let j = journal(&root, "j.jsonl", &[cli_line(&["nope"], 0, None)]);
    let r = fallbacks(&root, &[j], true, None).unwrap();
    let id = r.outside[0].id.clone();
    (root, id)
}

#[test]
fn a_stored_entry_blocks_standing_and_is_the_fourth_line_of_lift() {
    let (root, id) = blocked("blocks");
    let s = standing(&root).unwrap();
    assert!(s.blocks(), "{s:#?}");
    assert_eq!(ids_of(&s), std::slice::from_ref(&id));
    assert_eq!(s.blocking.fallbacks[0].kind, "cli");
    assert_eq!(s.blocking.fallbacks[0].entry, "nope");
    assert_eq!(s.blocking.fallbacks[0].status, Some(0));
    assert_eq!(s.blocking_count(), 1);
    let lines = lift_blockers(&s, "my-repo");
    assert_eq!(lines.len(), 1, "{lines:#?}");
    assert!(
        lines[0].contains("1 fallback the front door handed back to the original")
            && lines[0].contains(&id)
            && lines[0].contains(
                "rust-anything obligations fallbacks <journal> --repo my-repo --inputs <file>"
            )
            && lines[0].contains("rust-anything obligations waive <id>")
            && lines[0].contains("--check"),
        "{}",
        lines[0]
    );
    let text = standing_text(&s);
    assert!(text.contains(&id) && text.contains("nope"), "{text}");
    let json = serde_json::to_value(&s).unwrap();
    assert_eq!(json["blocking"]["fallbacks"][0]["id"], id);

    // Sur un dépôt où le reste bloque aussi, c'est la dernière ligne, après les trois autres.
    let raw = cli_repo("blocks-all");
    put(&raw, FALLBACKS_FILE, &get(&root, FALLBACKS_FILE));
    let s = standing(&raw).unwrap();
    let lines = lift_blockers(&s, "r");
    assert!(lines.len() >= 3, "{lines:#?}");
    assert!(
        lines.last().unwrap().contains("fallback"),
        "the fallbacks are the last line: {lines:#?}"
    );
    assert!(
        lines[..lines.len() - 1]
            .iter()
            .all(|l| !l.contains("handed back")),
        "{lines:#?}"
    );
}

fn ids_of(s: &rust_anything::obligations::standing::Standing) -> Vec<String> {
    ids(&s.blocking.fallbacks)
}

#[test]
fn the_first_way_out_is_a_recorded_case_with_the_same_arguments() {
    let (root, id) = blocked("out-recorded");
    assert!(standing(&root).unwrap().blocks());
    cli_case(&root, "c-nope", &["nope"]);
    let s = standing(&root).unwrap();
    assert!(!s.blocks(), "{s:#?}");
    assert!(
        s.notes
            .iter()
            .any(|n| n.contains(&id) && n.contains("has a recorded case now")),
        "{:?}",
        s.notes
    );
    // Les mêmes arguments avec un autre mot ne suffisent pas.
    let (root, _) = blocked("out-recorded-near");
    cli_case(&root, "c-near", &["nope", "extra"]);
    assert!(standing(&root).unwrap().blocks());
    cli_case(&root, "c-near2", &["NOPE"]);
    assert!(standing(&root).unwrap().blocks());
}

#[test]
fn a_recorded_case_that_failed_does_not_record_the_entry() {
    let (root, _) = blocked("out-recorded-failed");
    put(
        &root,
        "rust/app-cases/c-nope.toml",
        "args = [\"nope\"]\nstatus = \"failed\"\n",
    );
    assert!(
        standing(&root).unwrap().blocks(),
        "a case that exits 1 says nothing about a line the original served"
    );
}

#[test]
fn the_second_way_out_is_the_registry_explaining_the_entry_and_it_says_so() {
    let root = cli_repo("out-explained");
    decide(&root);
    // Un fichier rangé à la main avec une ligne que le registre lit.
    put(
        &root,
        FALLBACKS_FILE,
        &(cli_line(&["build", "--out", "d"], 0, None) + "\n"),
    );
    let s = standing(&root).unwrap();
    assert!(!s.blocks(), "{s:#?}");
    assert!(
        s.notes
            .iter()
            .any(|n| n.contains("is explained by the registry now")),
        "{:?}",
        s.notes
    );
}

#[test]
fn the_third_way_out_is_waive_and_it_writes_an_adr_and_refuses_what_does_not_block() {
    let (root, id) = blocked("out-waive");
    let done = waive(&root, std::slice::from_ref(&id), "the original handles it").unwrap();
    assert_eq!(done.items, std::slice::from_ref(&id));
    let s = standing(&root).unwrap();
    assert!(!s.blocks(), "{s:#?}");
    assert!(s.waived.iter().any(|w| w.id == id), "{s:#?}");
    let adr = get(&root, ADR_FILE);
    assert!(
        adr.contains(&id) && adr.contains("the original handles it"),
        "{adr}"
    );
    assert!(adr.contains("fallback"), "{adr}");

    // Une entrée qui ne bloque pas ne se lève pas: rien n'est écrit.
    let root = cli_repo("out-waive-refused");
    decide(&root);
    put(
        &root,
        FALLBACKS_FILE,
        &(cli_line(&["build", "--out", "d"], 0, None) + "\n"),
    );
    let explained = get(&root, FALLBACKS_FILE);
    let first = serde_json::from_str::<Value>(explained.lines().next().unwrap()).unwrap();
    assert_eq!(first["args"][0], "build");
    let j = journal(
        &root,
        "j.jsonl",
        &[cli_line(&["build", "--out", "d"], 0, None)],
    );
    let r = report(&root, &[j]);
    let known = r
        .candidates
        .iter()
        .chain(&r.outside)
        .map(|i| i.id.clone())
        .next();
    let known = known.expect("an id");
    let before_adr = root.join(ADR_FILE).exists();
    let message = format!(
        "{:#}",
        waive(&root, std::slice::from_ref(&known), "no").expect_err("an entry that does not block")
    );
    assert!(
        message.contains(&known) || message.contains("nothing to waive"),
        "{message}"
    );
    assert_eq!(root.join(ADR_FILE).exists(), before_adr, "nothing written");
    let message = format!(
        "{:#}",
        waive(
            &root,
            &["fallback:cli#0000000000000000".to_string()],
            "no because"
        )
        .expect_err("an unknown id")
    );
    assert!(message.contains("nothing to waive"), "{message}");
}

#[test]
fn a_pattern_waives_every_fallback_it_matches_and_only_those() {
    let root = cli_repo("out-pattern");
    decide(&root);
    let j = journal(
        &root,
        "j.jsonl",
        &[cli_line(&["nope"], 0, None), cli_line(&["other"], 0, None)],
    );
    let r = fallbacks(&root, &[j], true, None).unwrap();
    assert_eq!(r.outside.len(), 2);
    let done = waive(
        &root,
        &["fallback:cli#*".to_string()],
        "all of these are the demo's",
    )
    .unwrap();
    assert_eq!(done.items.len(), 2, "{done:?}");
    assert_eq!(done.pattern.as_deref(), Some("fallback:cli#*"));
    assert!(!standing(&root).unwrap().blocks());
    let message = format!(
        "{:#}",
        waive(&root, &["fallback:http#*".to_string()], "nothing matches").expect_err("no match")
    );
    assert!(
        message.contains("matches no obligation that blocks"),
        "{message}"
    );
}

#[test]
fn an_entry_with_another_stdin_than_the_recorded_case_still_blocks() {
    let root = cli_repo("stdin-blocks");
    decide(&root);
    let stored = cli_line(&["nope"], 0, Some(b"input A\n"));
    put(&root, FALLBACKS_FILE, &(stored + "\n"));
    cli_case(&root, "c-nope", &["nope"]);
    put(&root, "rust/app-cases/c-nope.stdin", "input B\n");
    let s = standing(&root).unwrap();
    assert_eq!(s.blocking.fallbacks.len(), 1, "{s:#?}");
    // Le même stdin lève le blocage.
    put(&root, "rust/app-cases/c-nope.stdin", "input A\n");
    assert!(!standing(&root).unwrap().blocks());
    // Une entrée sans stdin (le terminal) se contente des arguments.
    put(
        &root,
        FALLBACKS_FILE,
        &(cli_line(&["nope"], 0, None) + "\n"),
    );
    put(&root, "rust/app-cases/c-nope.stdin", "anything\n");
    assert!(!standing(&root).unwrap().blocks());
}

#[test]
fn a_stored_entry_the_original_refused_still_blocks_because_a_hand_may_have_written_it() {
    let root = cli_repo("stored-refused");
    decide(&root);
    // Le journal aurait compté cette ligne comme refusée; rangée, elle n'est plus jugée par son statut.
    put(
        &root,
        FALLBACKS_FILE,
        &(cli_line(&["nope"], 2, None) + "\n"),
    );
    let s = standing(&root).unwrap();
    assert_eq!(s.blocking.fallbacks.len(), 1, "{s:#?}");
    assert_eq!(s.blocking.fallbacks[0].status, Some(2));
}

#[test]
fn an_invalid_stored_file_is_an_error_that_lift_reports_as_not_checked() {
    let root = cli_repo("stored-invalid");
    put(
        &root,
        FALLBACKS_FILE,
        &format!(
            "{}\n{{\"v\":3}}\nnot json\n{}\n",
            cli_line(&["nope"], 0, None),
            http_line("GET", "/a", Some(200), None)
        ),
    );
    let message = format!("{:#}", standing(&root).expect_err("an invalid stored file"));
    assert!(
        message.contains("invalid rust/obligations-fallbacks.jsonl"),
        "{message}"
    );
    for line in [2, 3, 4] {
        assert!(
            message.contains(&format!("{FALLBACKS_FILE}:{line}")),
            "{message}"
        );
    }
    // Les autres commandes qui lisent l'état ne disent pas « rien ne bloque » non plus.
    let o = run(&["obligations", root.to_str().unwrap(), "--check"]);
    assert!(!o.status.success(), "{}", out(&o));
    assert!(
        out(&o).contains("invalid rust/obligations-fallbacks.jsonl"),
        "{}",
        out(&o)
    );
    let o = run(&[
        "obligations",
        "waive",
        "x",
        "--reason",
        "long enough reason",
        "--repo",
        root.to_str().unwrap(),
    ]);
    assert!(!o.status.success(), "{}", out(&o));
    assert!(!root.join(ADR_FILE).exists());
}

#[test]
fn a_stored_file_that_is_a_folder_is_not_read_as_empty() {
    let root = cli_repo("stored-dir");
    std::fs::create_dir_all(root.join(FALLBACKS_FILE)).unwrap();
    let message = format!(
        "{:#}",
        standing(&root).expect_err("a folder is not a stored file")
    );
    assert!(message.contains(FALLBACKS_FILE), "{message}");
}

// ---------------------------------------------------------------------------------------------
// HTTP, et le binaire.

#[test]
fn an_http_entry_outside_the_registry_blocks_and_a_recorded_request_lifts_it() {
    let root = http_repo("http-blocks");
    decide(&root);
    let j = journal(
        &root,
        "j.jsonl",
        &[
            http_line("GET", "/nothing/here", Some(200), None),
            http_line("GET", "/health", Some(200), None),
        ],
    );
    let r = fallbacks(&root, &[j], true, None).unwrap();
    assert_eq!(r.outside.len(), 1, "{r:#?}");
    let id = r.outside[0].id.clone();
    assert!(id.starts_with("fallback:http#"));
    let s = standing(&root).unwrap();
    assert_eq!(ids_of(&s), std::slice::from_ref(&id), "{s:#?}");
    assert_eq!(s.blocking.fallbacks[0].kind, "http");
    assert_eq!(s.blocking.fallbacks[0].entry, "GET /nothing/here");
    http_case(&root, "h-nothing", "GET", "/nothing/here", 200);
    assert!(!standing(&root).unwrap().blocks());
    // Un cas qui répond 404 n'enregistre pas ce que l'original a servi en 200.
    let root = http_repo("http-blocks-404");
    decide(&root);
    put(
        &root,
        FALLBACKS_FILE,
        &(http_line("GET", "/nothing/here", Some(200), None) + "\n"),
    );
    http_case(&root, "h-nothing", "GET", "/nothing/here", 404);
    assert!(standing(&root).unwrap().blocks());
}

#[test]
fn the_binary_prints_the_report_as_json_and_the_text_and_refuses_a_bad_journal() {
    let (root, j) = sorted_cli("binary");
    let o = run(&[
        "obligations",
        "fallbacks",
        j.to_str().unwrap(),
        "--repo",
        root.to_str().unwrap(),
        "--json",
    ]);
    assert!(o.status.success(), "{}", out(&o));
    let v: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(v["schema"], FALLBACKS_SCHEMA);
    assert_eq!(v["kind"], "cli");
    assert_eq!(v["distinct"], 4);
    assert_eq!(v["outside"][0]["entry"], "nope");
    assert!(v.get("stored").is_none() && v.get("inputs").is_none());

    let o = run(&[
        "obligations",
        "fallbacks",
        j.to_str().unwrap(),
        "--repo",
        root.to_str().unwrap(),
        "--write",
    ]);
    assert!(o.status.success(), "{}", out(&o));
    let text = out(&o);
    assert!(
        text.contains("outside the registry: 1") && text.contains("review them before committing"),
        "{text}"
    );
    assert_eq!(stored_lines(&root).len(), 1);

    let bad = root.join("bad.jsonl");
    std::fs::write(&bad, "nonsense\n").unwrap();
    let o = run(&[
        "obligations",
        "fallbacks",
        bad.to_str().unwrap(),
        "--repo",
        root.to_str().unwrap(),
    ]);
    assert!(!o.status.success());
    assert!(
        out(&o).contains("invalid journal, nothing was applied"),
        "{}",
        out(&o)
    );

    // `--check` le montre, et `waive` lève par l'identifiant.
    let o = run(&["obligations", root.to_str().unwrap(), "--check"]);
    assert!(out(&o).contains("fallback:cli#"), "{}", out(&o));
    let id = stored_id(&root);
    let o = run(&[
        "obligations",
        "waive",
        &id,
        "--reason",
        "the original keeps this one",
        "--repo",
        root.to_str().unwrap(),
    ]);
    assert!(o.status.success(), "{}", out(&o));
    let s = standing(&root).unwrap();
    assert!(s.blocking.fallbacks.is_empty(), "{s:#?}");
}

fn stored_id(root: &Path) -> String {
    let r = report(
        root,
        &[journal(
            root,
            "again.jsonl",
            &[cli_line(&["nope"], 0, None)],
        )],
    );
    r.outside[0].id.clone()
}

#[test]
fn a_route_family_that_is_only_partly_read_explains_nothing() {
    // Le fixture prend un préfixe dans l'environnement: la famille est partielle, et dans le doute
    // aucune requête n'est expliquée, même `GET /health` que le source déclare.
    let root = repo("ts-server", "http", "http-partial");
    let j = journal(
        &root,
        "j.jsonl",
        &[
            http_line("GET", "/health", Some(200), None),
            http_line("POST", "/users", Some(201), None),
        ],
    );
    let r = report(&root, &[j]);
    assert_eq!(
        (r.explained, r.candidates.len(), r.outside.len()),
        (0, 0, 2),
        "{r:#?}"
    );
    assert!(
        r.outside.iter().all(|o| o.note.contains("partial")),
        "{:?}",
        r.outside
    );
}

// ---------------------------------------------------------------------------------------------
// Ce dont on ne sait que la taille: une ligne `skipped` et un journal plein bloquent.

const SKIPPED: &str = "{\"v\":1,\"kind\":\"skipped\",\"bytes\":70000,\"fnv\":\"af63dc4c8601ec8c\"}";

/// Un journal de plus d'un mégaoctet de lignes valides: le front door a cessé d'écrire.
fn full_journal(root: &Path, line: &str) -> PathBuf {
    let mut text = String::new();
    while text.len() < 1024 * 1024 {
        text.push_str(line);
        text.push('\n');
    }
    let path = root.join("full.jsonl");
    std::fs::write(&path, &text).unwrap();
    path
}

/// L'entrée dont le genre est `kind` parmi celles qui bloquent, pour ce dépôt.
fn blocking_of(root: &Path, kind: &str) -> Vec<rust_anything::obligations::standing::FallbackItem> {
    standing(root)
        .unwrap()
        .blocking
        .fallbacks
        .into_iter()
        .filter(|f| f.kind == kind)
        .collect()
}

#[test]
fn a_skipped_line_blocks_is_never_recorded_or_explained_and_only_a_waiver_lifts_it() {
    let root = cli_repo("skipped");
    decide(&root);
    let j = journal(&root, "j.jsonl", &[SKIPPED.to_string()]);
    let r = fallbacks(&root, &[j], true, None).unwrap();
    assert_eq!(
        (r.recorded, r.explained, r.candidates.len(), r.refused),
        (0, 0, 0, 0),
        "{r:#?}"
    );
    assert_eq!(r.outside.len(), 1, "{r:#?}");
    let id = r.outside[0].id.clone();
    assert!(id.starts_with("fallback:skipped#"), "{id}");
    assert!(r.outside[0].note.contains("fresh journal"), "{r:#?}");
    // Rangée avec sa taille, et rien d'autre.
    let lines = stored_lines(&root);
    assert_eq!(
        lines,
        [json!({"v": 1, "kind": "skipped", "bytes": 70000, "fnv": "af63dc4c8601ec8c"})]
    );

    // Elle bloque `standing` et `lift`, et dit quoi faire.
    let s = standing(&root).unwrap();
    assert!(s.blocks(), "{s:#?}");
    let items = blocking_of(&root, "skipped");
    assert_eq!(ids(&items), std::slice::from_ref(&id));
    assert!(items[0].entry.contains("70000"), "{:?}", items[0]);
    let lift = lift_blockers(&s, "my-repo");
    assert!(
        lift.len() == 1 && lift[0].contains(&id) && lift[0].contains("fresh journal"),
        "{lift:#?}"
    );
    assert!(standing_text(&s).contains("fresh journal"));
    let json = serde_json::to_value(&s).unwrap();
    assert_eq!(json["blocking"]["fallbacks"][0]["kind"], "skipped");

    // Aucun cas, aucune règle du registre ne l'enregistre ni ne l'explique: ni les arguments
    // d'une commande que le registre lit, ni un cas de n'importe quelle forme.
    cli_case(&root, "c-any", &["build", "--out", "d"]);
    http_case(&root, "h-any", "GET", "/health", 200);
    assert!(standing(&root).unwrap().blocks());

    // Seule une levée la fait passer.
    waive(&root, std::slice::from_ref(&id), "a fixture's long line").unwrap();
    let after = standing(&root).unwrap();
    assert!(!after.blocks(), "{after:#?}");
    assert!(after.waived.iter().any(|w| w.id == id), "{after:#?}");
}

#[test]
fn a_journal_that_reached_its_bound_leaves_a_truncated_entry_that_blocks_until_it_is_waived() {
    let root = cli_repo("truncated");
    decide(&root);
    let path = full_journal(&root, &cli_line(&["build", "--out", "d"], 0, None));
    let size = std::fs::metadata(&path).unwrap().len();
    let digest = fnv(&std::fs::read(&path).unwrap());
    let r = fallbacks(&root, &[path], true, None).unwrap();
    let truncated: Vec<_> = r
        .outside
        .iter()
        .filter(|o| o.id.starts_with("fallback:truncated#"))
        .collect();
    assert_eq!(truncated.len(), 1, "{r:#?}");
    assert!(truncated[0].note.contains("fresh journal"), "{truncated:?}");
    assert!(
        truncated[0].entry.contains(&size.to_string()),
        "{truncated:?}"
    );
    assert_eq!((r.recorded, r.refused), (0, 0), "{r:#?}");
    assert!(
        stored_lines(&root)
            .iter()
            .any(|l| l == &json!({"v": 1, "kind": "truncated", "bytes": size, "fnv": digest})),
        "{}",
        get(&root, FALLBACKS_FILE)
    );

    let items = blocking_of(&root, "truncated");
    assert_eq!(items.len(), 1);
    let id = items[0].id.clone();
    let s = standing(&root).unwrap();
    assert!(s.blocks());
    assert!(
        lift_blockers(&s, "r")
            .iter()
            .any(|l| l.contains(&id) && l.contains("fresh journal"))
    );
    // Un cas qui a les mêmes arguments que la ligne répétée n'efface pas ce qui manque après.
    cli_case(&root, "c-build", &["build", "--out", "d"]);
    assert!(!blocking_of(&root, "truncated").is_empty());
    waive(
        &root,
        &[id],
        "the journal was cut and the rest was read by hand",
    )
    .unwrap();
    assert!(blocking_of(&root, "truncated").is_empty());
}

#[test]
fn a_skipped_and_a_truncated_entry_of_an_http_application_block_too() {
    let root = http_repo("http-unreadable");
    decide(&root);
    let path = full_journal(&root, &http_line("GET", "/health", Some(200), None));
    let mut text = std::fs::read_to_string(&path).unwrap();
    text.push_str(SKIPPED);
    text.push('\n');
    std::fs::write(&path, text).unwrap();
    let r = fallbacks(&root, &[path], true, None).unwrap();
    let kinds: Vec<&str> = r
        .outside
        .iter()
        .map(|o| o.id.split('#').next().unwrap())
        .collect();
    assert!(
        kinds.contains(&"fallback:skipped") && kinds.contains(&"fallback:truncated"),
        "{kinds:?}"
    );
    let s = standing(&root).unwrap();
    assert_eq!(s.blocking.fallbacks.len(), 2, "{s:#?}");
    let ids: Vec<String> = ids_of(&s);
    waive(&root, &ids, "both belong to a fixture").unwrap();
    assert!(!standing(&root).unwrap().blocks());
}

#[test]
fn a_stored_file_accepts_skipped_and_truncated_lines_and_a_journal_refuses_a_truncated_one() {
    for (kind, repo_of) in [
        ("cli", cli_repo as fn(&str) -> PathBuf),
        ("http", http_repo),
    ] {
        let root = repo_of(&format!("stored-unreadable-{kind}"));
        decide(&root);
        put(
            &root,
            FALLBACKS_FILE,
            &format!(
                "{SKIPPED}
{{\"v\":1,\"kind\":\"truncated\",\"bytes\":1048600,\"fnv\":\"af63dc4c8601ec8c\"}}
"
            ),
        );
        assert_eq!(
            standing(&root).unwrap().blocking.fallbacks.len(),
            2,
            "{kind}"
        );
        // Dans un journal, `truncated` n'est écrit par personne: c'est une faute.
        let j = journal(
            &root,
            "j.jsonl",
            &["{\"v\":1,\"kind\":\"truncated\",\"bytes\":9}".to_string()],
        );
        let message = err(fallbacks(&root, &[j], false, None));
        assert!(
            message.contains("expected cli, http or skipped"),
            "{message}"
        );
    }
}

#[test]
fn inputs_do_not_write_a_skipped_or_truncated_entry_and_say_why() {
    let root = cli_repo("inputs-unreadable");
    let j = journal(&root, "j.jsonl", &[SKIPPED.to_string()]);
    let inputs = root.join("inputs.jsonl");
    let r = fallbacks(&root, &[j], false, Some(&inputs)).unwrap();
    let i = r.inputs.expect("inputs report");
    assert_eq!((i.written, i.not_written.len()), (0, 1), "{i:#?}");
    assert!(i.not_written[0].why.contains("fresh journal"), "{i:#?}");
    assert!(i.not_written[0].why.contains("waive"), "{i:#?}");
    assert!(!inputs.exists(), "nothing to write: no file");
}

// ---------------------------------------------------------------------------------------------
// `--inputs` crée un fichier: il n'en remplace pas un, il ne crée pas de dossier.

/// Un journal avec une entrée qu'`--inputs` écrit (hors du registre) et un dépôt décidé.
fn writable(tag: &str) -> (PathBuf, PathBuf) {
    let root = cli_repo(tag);
    let j = journal(&root, "j.jsonl", &[cli_line(&["nope"], 0, None)]);
    (root, j)
}

#[test]
fn an_inputs_target_that_exists_is_never_replaced() {
    let (root, j) = writable("inputs-exists");
    put(&root, "src/cli.ts", "the source\n");
    let target = root.join("src/cli.ts");
    let message = err(fallbacks(
        &root,
        std::slice::from_ref(&j),
        true,
        Some(&target),
    ));
    assert!(
        message.contains("already exists: remove it or name another file"),
        "{message}"
    );
    assert_eq!(get(&root, "src/cli.ts"), "the source\n");
    // Rien n'a été rangé non plus: la cible se juge avant toute écriture.
    assert!(!root.join(FALLBACKS_FILE).exists());
    // Un lien (même pendant) existe aussi: il n'est pas suivi.
    #[cfg(unix)]
    {
        let link = root.join("link.jsonl");
        std::os::unix::fs::symlink(root.join("nowhere"), &link).unwrap();
        let message = err(fallbacks(&root, &[j], false, Some(&link)));
        assert!(message.contains("already exists"), "{message}");
        assert!(!root.join("nowhere").exists());
    }
}

#[test]
fn an_inputs_target_in_a_folder_that_does_not_exist_makes_no_folder() {
    let (root, j) = writable("inputs-parent");
    let target = root.join("not").join("there").join("inputs.jsonl");
    let message = err(fallbacks(&root, &[j], true, Some(&target)));
    assert!(message.contains("does not exist"), "{message}");
    assert!(!root.join("not").exists(), "no folder is created");
    assert!(!root.join(FALLBACKS_FILE).exists());
}

#[test]
fn with_nothing_to_write_no_file_is_created_and_the_report_does_not_name_one() {
    let root = cli_repo("inputs-nothing");
    // Une entrée refusée par l'original: rien à enregistrer.
    let j = journal(&root, "j.jsonl", &[cli_line(&["nope"], 2, None)]);
    let inputs = root.join("inputs.jsonl");
    let r = fallbacks(&root, &[j], false, Some(&inputs)).unwrap();
    let i = r.inputs.clone().expect("inputs report");
    assert_eq!(i.written, 0);
    assert!(!inputs.exists(), "no file");
    let text = rust_anything::obligations::standing::fallbacks_text(&r);
    assert!(text.contains("no file was created"), "{text}");
    assert!(!text.contains("inputs.jsonl"), "{text}");
    let json = serde_json::to_value(&r).unwrap();
    assert!(json["inputs"].get("path").is_none(), "{json}");
    // Une cible qui existe, quand il n'y a rien à y écrire, ne gêne pas.
    std::fs::write(&inputs, "mine\n").unwrap();
    let r = fallbacks(
        &root,
        &[journal(&root, "k.jsonl", &[cli_line(&["x"], 2, None)])],
        false,
        Some(&inputs),
    )
    .unwrap();
    assert_eq!(r.inputs.unwrap().written, 0);
    assert_eq!(std::fs::read_to_string(&inputs).unwrap(), "mine\n");
}

#[test]
fn the_inputs_file_that_is_written_is_new_and_named_in_the_report() {
    let (root, j) = writable("inputs-new");
    let inputs = root.join("fresh.jsonl");
    let r = fallbacks(&root, &[j], false, Some(&inputs)).unwrap();
    let i = r.inputs.expect("inputs report");
    assert_eq!(i.written, 1);
    assert_eq!(
        i.path.as_deref(),
        Some(inputs.display().to_string().as_str())
    );
    assert!(inputs.exists());
}

// ---------------------------------------------------------------------------------------------
// Les avertissements sont dans le JSON, et quand `--inputs` écrit.

const REVIEW: &str = "review them before committing";

fn warnings_of(o: &Output) -> Vec<String> {
    let v: Value = serde_json::from_slice(&o.stdout).unwrap();
    v["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|w| w.as_str().unwrap().to_string())
        .collect()
}

#[test]
fn the_review_warning_is_in_the_json_and_when_inputs_writes_and_only_when_something_is_written() {
    let (root, j) = writable("warn-review");
    let base = [
        "obligations",
        "fallbacks",
        j.to_str().unwrap(),
        "--repo",
        root.to_str().unwrap(),
        "--json",
    ];
    // Rien n'est écrit: pas d'avertissement.
    let o = run(&base);
    assert!(o.status.success(), "{}", out(&o));
    assert!(
        warnings_of(&o).iter().all(|w| !w.contains(REVIEW)),
        "{:?}",
        warnings_of(&o)
    );
    // `--inputs` écrit, sans `--write`.
    let inputs = root.join("i.jsonl");
    let mut args = base.to_vec();
    args.extend(["--inputs", inputs.to_str().unwrap()]);
    let o = run(&args);
    assert!(o.status.success(), "{}", out(&o));
    assert!(
        warnings_of(&o).iter().any(|w| w.contains(REVIEW)),
        "{}",
        out(&o)
    );
    // `--write` range quelque chose.
    let mut args = base.to_vec();
    args.push("--write");
    let o = run(&args);
    assert!(o.status.success(), "{}", out(&o));
    assert!(
        warnings_of(&o).iter().any(|w| w.contains(REVIEW)),
        "{}",
        out(&o)
    );
    // `--write` une seconde fois: rien de neuf, rien d'écrit, pas d'avertissement.
    let o = run(&args);
    assert!(o.status.success(), "{}", out(&o));
    assert!(warnings_of(&o).iter().all(|w| !w.contains(REVIEW)));
}

// ---------------------------------------------------------------------------------------------
// Ce qui enregistre une entrée.

#[test]
fn a_case_that_adds_environment_variables_does_not_record_the_entry() {
    let root = cli_repo("env-case");
    let j = journal(&root, "j.jsonl", &[cli_line(&["nope"], 0, None)]);
    put(
        &root,
        "rust/app-cases/c-env.toml",
        "args = [\"nope\"]\n\n[env.add]\nMODE = \"other\"\n",
    );
    let r = report(&root, std::slice::from_ref(&j));
    assert_eq!((r.recorded, r.outside.len()), (0, 1), "{r:#?}");
    // Le même cas sans variable l'enregistre.
    put(&root, "rust/app-cases/c-env.toml", "args = [\"nope\"]\n");
    let r = report(&root, &[j]);
    assert_eq!((r.recorded, r.outside.len()), (1, 0), "{r:#?}");
}

#[test]
fn a_recorded_request_with_a_body_does_not_record_an_entry_without_one() {
    let root = http_repo("body-case-only");
    put(
        &root,
        "rust/app-cases/http/h-body.toml",
        "[request]\nmethod = \"POST\"\npath = \"/nothing/here\"\nbody = \"payload\"\n\n[response]\nstatus = 200\n",
    );
    let j = journal(
        &root,
        "j.jsonl",
        &[http_line("POST", "/nothing/here", Some(200), None)],
    );
    let r = report(&root, &[j]);
    assert_eq!((r.recorded, r.outside.len()), (0, 1), "{r:#?}");
    // Avec le même corps de part et d'autre, elle est enregistrée.
    let j = journal(
        &root,
        "k.jsonl",
        &[http_line(
            "POST",
            "/nothing/here",
            Some(200),
            Some(b"payload"),
        )],
    );
    let r = report(&root, &[j]);
    assert_eq!((r.recorded, r.outside.len()), (1, 0), "{r:#?}");
}

/// Un cas dit aussi son corps en base64 (`body_base64`: des octets qui ne sont pas de l'UTF-8) ou
/// par un fichier (`body_file`, dans un cas écrit à la main). Un tel cas envoie un corps: lu comme
/// « sans corps », il enregistrait un repli qui n'en a pas.
#[test]
fn a_recorded_request_with_a_base64_or_a_file_body_does_not_record_an_entry_without_one() {
    let root = http_repo("body-other-forms");
    let case = |body: &str| {
        format!(
            "[request]\nmethod = \"POST\"\npath = \"/nothing/here\"\n{body}\n\n[response]\nstatus = 200\n"
        )
    };
    let counts = |journal: &PathBuf| {
        let r = report(&root, std::slice::from_ref(journal));
        (r.recorded, r.outside.len())
    };
    let line = |body: Option<&[u8]>| http_line("POST", "/nothing/here", Some(200), body);
    // 0xff 0xfe 0x00 0x01 n'est pas de l'UTF-8: `app record` l'écrit en base64 (`//4AAQ==`).
    let raw: &[u8] = &[0xff, 0xfe, 0x00, 0x01];
    let without = journal(&root, "none.jsonl", &[line(None)]);
    let same = journal(&root, "same.jsonl", &[line(Some(raw))]);
    let other = journal(
        &root,
        "other.jsonl",
        &[line(Some(&[0xff, 0xfe, 0x00, 0x02]))],
    );
    let text = journal(&root, "text.jsonl", &[line(Some(b"payload"))]);

    let toml = "rust/app-cases/http/h-body.toml";
    put(&root, toml, &case("body_base64 = \"//4AAQ==\""));
    assert_eq!(counts(&without), (0, 1), "a base64 body is a body");
    assert_eq!(counts(&other), (0, 1), "other bytes are another request");
    assert_eq!(counts(&same), (1, 0), "the same bytes are the same request");

    // Un corps que le haut du cas ne donne pas n'est celui d'aucun repli: ni « sans corps », ni
    // les octets du fichier, que cette lecture n'ouvre pas.
    put(&root, "rust/app-cases/http/payload.txt", "payload");
    for unread in [
        "body_file = \"payload.txt\"",
        "body_base64 = \"not base64\"",
        "body = \"payload\"\nbody_base64 = \"cGF5bG9hZA==\"",
        "body = 7",
    ] {
        put(&root, toml, &case(unread));
        assert_eq!(counts(&without), (0, 1), "{unread}");
        assert_eq!(counts(&text), (0, 1), "{unread}");
    }

    // Un corps vide vaut aucun corps, dans les deux écritures.
    for empty in ["body = \"\"", "body_base64 = \"\""] {
        put(&root, toml, &case(empty));
        assert_eq!(counts(&without), (1, 0), "{empty}");
    }
}

// ---------------------------------------------------------------------------------------------
// Une taille n'identifie pas: ce qui n'a pas été écrit est identifié par son empreinte aussi.

fn skipped_line(bytes: u64, fnv: &str) -> String {
    format!("{{\"v\":1,\"kind\":\"skipped\",\"bytes\":{bytes},\"fnv\":\"{fnv}\"}}")
}

#[test]
fn a_waiver_of_a_skipped_line_does_not_cover_another_one_of_the_same_size() {
    let root = cli_repo("skipped-same-size");
    decide(&root);
    let first = journal(&root, "a.jsonl", &[skipped_line(70000, "0000000000000001")]);
    let r = fallbacks(&root, &[first], true, None).unwrap();
    let old = r.outside[0].id.clone();
    waive(&root, std::slice::from_ref(&old), "a fixture's long line").unwrap();
    assert!(!standing(&root).unwrap().blocks());

    // Un autre repli trop long, de la même taille, d'une autre empreinte.
    let second = journal(&root, "b.jsonl", &[skipped_line(70000, "0000000000000002")]);
    let r = fallbacks(&root, &[second], true, None).unwrap();
    assert_eq!(r.outside.len(), 1, "{r:#?}");
    let new = r.outside[0].id.clone();
    assert_ne!(new, old, "the same size is not the same fallback");
    let s = standing(&root).unwrap();
    assert!(s.blocks(), "{s:#?}");
    assert_eq!(
        ids(&blocking_of(&root, "skipped")),
        std::slice::from_ref(&new)
    );
    assert!(s.waived.iter().any(|w| w.id == old), "{s:#?}");
    assert!(!s.waived.iter().any(|w| w.id == new), "{s:#?}");
    assert!(lift_blockers(&s, "r").iter().any(|l| l.contains(&new)));

    // Le journal relu une seconde fois ne crée pas de doublon et la levée tient.
    waive(&root, std::slice::from_ref(&new), "the second one too").unwrap();
    let again = journal(
        &root,
        "c.jsonl",
        &[
            skipped_line(70000, "0000000000000001"),
            skipped_line(70000, "0000000000000002"),
        ],
    );
    let r = fallbacks(&root, &[again.clone(), again], true, None).unwrap();
    assert_eq!(r.outside.len(), 2, "{r:#?}");
    assert!(r.outside.iter().all(|o| o.waived.is_some()), "{r:#?}");
    assert!(!standing(&root).unwrap().blocks());
    assert_eq!(
        stored_lines(&root).len(),
        2,
        "{}",
        get(&root, FALLBACKS_FILE)
    );
}

#[test]
fn two_skipped_lines_of_one_size_and_two_digests_are_two_entries() {
    let root = cli_repo("skipped-two-digests");
    decide(&root);
    let j = journal(
        &root,
        "j.jsonl",
        &[
            skipped_line(70000, "0000000000000001"),
            skipped_line(70000, "0000000000000002"),
            skipped_line(70000, "0000000000000002"),
        ],
    );
    let r = fallbacks(&root, &[j], true, None).unwrap();
    assert_eq!(r.outside.len(), 2, "{r:#?}");
    assert_ne!(r.outside[0].id, r.outside[1].id);
    assert_eq!(stored_lines(&root).len(), 2);
}

#[test]
fn a_waiver_of_a_full_journal_does_not_cover_another_full_journal_of_the_same_size() {
    let root = cli_repo("truncated-same-size");
    decide(&root);
    let a = full_journal(&root, &cli_line(&["build", "--out", "d"], 0, None));
    let size = std::fs::metadata(&a).unwrap().len();
    let r = fallbacks(&root, std::slice::from_ref(&a), true, None).unwrap();
    let old = r
        .outside
        .iter()
        .find(|o| o.id.starts_with("fallback:truncated#"))
        .unwrap()
        .id
        .clone();
    waive(
        &root,
        std::slice::from_ref(&old),
        "the journal was read by hand",
    )
    .unwrap();
    assert!(blocking_of(&root, "truncated").is_empty());

    // Un autre journal plein, de la même taille mais d'un autre contenu: même longueur de ligne.
    let a_copy = root.join("full-a.jsonl");
    std::fs::copy(&a, &a_copy).unwrap();
    let b = full_journal(&root, &cli_line(&["build", "--out", "e"], 0, None));
    assert_eq!(std::fs::metadata(&b).unwrap().len(), size);
    let r = fallbacks(&root, &[b], true, None).unwrap();
    let new = r
        .outside
        .iter()
        .find(|o| o.id.starts_with("fallback:truncated#"))
        .unwrap()
        .id
        .clone();
    assert_ne!(new, old);
    assert_eq!(
        ids(&blocking_of(&root, "truncated")),
        std::slice::from_ref(&new)
    );
    let s = standing(&root).unwrap();
    assert!(
        s.blocks() && !s.waived.iter().any(|w| w.id == new),
        "{s:#?}"
    );

    // Le même journal relu deux fois: une seule entrée, toujours levée.
    waive(&root, std::slice::from_ref(&new), "this one too").unwrap();
    let r = fallbacks(&root, &[a_copy.clone(), a_copy], true, None).unwrap();
    let trunc: Vec<_> = r
        .outside
        .iter()
        .filter(|o| o.id.starts_with("fallback:truncated#"))
        .collect();
    assert_eq!(trunc.len(), 1, "{r:#?}");
    assert!(trunc[0].waived.is_some(), "{r:#?}");
    assert!(!standing(&root).unwrap().blocks());
}

#[test]
fn a_skipped_or_truncated_line_without_its_digest_is_a_fault_in_a_journal_and_in_the_stored_file() {
    let root = cli_repo("no-digest");
    for (name, line) in [
        ("skipped", "{\"v\":1,\"kind\":\"skipped\",\"bytes\":70000}"),
        (
            "skipped-fnv-only",
            "{\"v\":1,\"kind\":\"skipped\",\"fnv\":\"0000000000000001\"}",
        ),
        (
            "skipped-upper",
            "{\"v\":1,\"kind\":\"skipped\",\"bytes\":1,\"fnv\":\"ABCDEF0123456789\"}",
        ),
    ] {
        let j = journal(&root, &format!("{name}.jsonl"), &[line.to_string()]);
        assert!(
            fallbacks(&root, &[j], false, None).is_err(),
            "{name}: {line}"
        );
    }
    put(
        &root,
        FALLBACKS_FILE,
        "{\"v\":1,\"kind\":\"truncated\",\"bytes\":1048600}\n",
    );
    assert!(
        standing(&root).is_err(),
        "a stored truncated line needs its digest"
    );
}

// ---------------------------------------------------------------------------------------------
// L'outil MCP `obligations_fallbacks`: la même commande, et il écrit quand on le lui demande.

/// Un appel d'outil comme le fait le serveur: le résultat de `tools/call`.
fn tool(arguments: Value) -> Value {
    rust_anything::mcp::handle(&json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": { "name": "obligations_fallbacks", "arguments": arguments } }))
    .unwrap()["result"]
        .clone()
}

#[test]
fn the_mcp_tool_sorts_writes_the_stored_file_and_creates_the_inputs_file_but_never_overwrites() {
    let (root, j) = sorted_cli("mcp-tool");
    // Une ligne sautée: l'avertissement doit arriver jusque dans la réponse de l'outil.
    let mut text = std::fs::read_to_string(&j).unwrap();
    text.push_str("{\"v\":1,\"kind\":\"skipped\",\"bytes\":70000,\"fnv\":\"af63dc4c8601ec8c\"}\n");
    std::fs::write(&j, text).unwrap();
    let inputs = root.join("inputs.jsonl");

    // Sans `write` ni `inputs`: il lit et ne range rien.
    let read = tool(json!({ "repo": root, "journals": [j] }));
    assert_eq!(read["isError"], false, "{read}");
    assert!(!root.join(FALLBACKS_FILE).exists() && !inputs.exists());
    let s = &read["structuredContent"];
    assert_eq!(s["schema"], FALLBACKS_SCHEMA, "{s}");
    assert_eq!(s["outside"].as_array().unwrap().len(), 2, "{s}");
    assert_eq!(s["refused"], 1, "{s}");
    assert!(
        s["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w.as_str().unwrap().contains("too long to be written")),
        "{s}"
    );

    // Avec `write` et `inputs`: le fichier rangé et le fichier d'inputs sont écrits.
    let done = tool(json!({ "repo": root, "journals": [j], "write": true, "inputs": inputs }));
    assert_eq!(done["isError"], false, "{done}");
    let s = &done["structuredContent"];
    assert_eq!(s["stored"]["path"], FALLBACKS_FILE, "{s}");
    assert_eq!(s["stored"]["added"], 2, "{s}");
    let stored = stored_lines(&root);
    assert_eq!(stored.len(), 2);
    assert!(
        stored.iter().any(|l| l["args"] == json!(["nope"])),
        "{stored:?}"
    );
    assert!(s["inputs"]["written"].as_u64().unwrap() >= 1, "{s}");
    assert!(inputs.is_file(), "the inputs file is created");
    let created = std::fs::read_to_string(&inputs).unwrap();
    assert!(created.contains("\"nope\""), "{created}");
    assert!(
        s["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w.as_str().unwrap().contains("too long to be written")),
        "{s}"
    );

    // Une cible d'inputs qui existe est refusée, et rien n'est réécrit.
    let before_inputs = std::fs::read_to_string(&inputs).unwrap();
    let again = tool(json!({ "repo": root, "journals": [j], "inputs": inputs }));
    assert_eq!(again["isError"], true, "{again}");
    assert_eq!(std::fs::read_to_string(&inputs).unwrap(), before_inputs);
}
