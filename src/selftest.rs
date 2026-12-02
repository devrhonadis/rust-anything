//! `selftest`: does the checking itself catch what it claims to catch?
//!
//! For each language whose toolchain is on `PATH`, a tiny built-in original is bridged and
//! recorded in a scratch folder. Then deliberately wrong ports are planted, one after another,
//! and `diff` (and, when `diff` passes, `gate`) must refuse each of them; the recording is
//! tampered with and `gate` must notice; and one correct port must pass. The result is a table
//! of planted bug against caught or not caught.
//!
//! A bug is "caught" only when the check that is meant to refuse it does: a hard-coded table of
//! the recorded results has to fail `literals`, not merely a build, so each row names the
//! check it expects. Rows that are not caught by design are listed as known gaps with the
//! reason and the mitigation the docs give (`fuzz`, a note in the gate's output), and the
//! selftest checks that mitigation too. `strict` turns known gaps into failures.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::Serialize;
use serde_json::{Value, json};

use crate::bridge::{self, Manifest};
use crate::harness::{self, CASES, DiffOptions, RecordOptions};
use crate::lang::Lang;

/// Languages with a built-in original, in the order they run.
const SUPPORTED: [Lang; 2] = [Lang::Ts, Lang::Python];

/// Every language `rust-anything` can bridge, for the `not run` lines.
const ALL: [Lang; 11] = [
    Lang::Ts,
    Lang::Python,
    Lang::C,
    Lang::Go,
    Lang::Ruby,
    Lang::Java,
    Lang::Kotlin,
    Lang::Php,
    Lang::Csharp,
    Lang::Powershell,
    Lang::Swift,
];

pub struct Options<'a> {
    /// Languages to test; every supported one when empty.
    pub langs: &'a [Lang],
    /// Leave the scratch folder in place and report where it is.
    pub keep: bool,
    /// Count a known gap as a failure.
    pub strict: bool,
    /// Run only the planted bugs with these ids (`hard-coded-table`); all of them when empty.
    pub only: &'a [String],
    /// Called with a line of progress before each planted bug runs.
    pub progress: Option<&'a dyn Fn(&str)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Status {
    /// `diff` or `gate` refused the planted bug, by the check it was expected to.
    Caught,
    /// Nothing refused it.
    NotCaught,
    /// Not caught, and documented as not caught; the mitigation the docs name did work.
    KnownGap,
    /// The correct port passed.
    Passed,
    /// The correct port was refused.
    Failed,
    /// Something refused it, but not the check that is meant to, or the row could not run.
    Unexpected,
}

#[derive(Debug, Clone, Serialize)]
pub struct Row {
    pub language: &'static str,
    /// Stable id of the planted bug.
    pub id: &'static str,
    pub bug: &'static str,
    pub status: Status,
    /// The command and checks that refused it (`diff`, `gate: literals`), or what answered
    /// instead.
    pub by: String,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct NotRun {
    pub language: &'static str,
    pub reason: String,
}

#[derive(Debug, Serialize)]
pub struct Report {
    pub schema: String,
    pub passed: bool,
    pub strict: bool,
    pub rows: Vec<Row>,
    pub not_run: Vec<NotRun>,
    /// The scratch folder, when `keep` left it behind.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scratch: Option<PathBuf>,
}

impl Report {
    pub fn count(&self, status: Status) -> usize {
        self.rows.iter().filter(|r| r.status == status).count()
    }
}

// --- the planted bugs --------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Plant {
    Good,
    NoOp,
    AlwaysThrows,
    WrongErrorType,
    Table,
    MarkedTable,
    Exits,
    ShellsOut,
    ShellsOutMarked,
    ReadsRecording,
    Prints,
    OutsideRecording,
    DeleteRecordedFrom,
    DeleteCases,
    LegacyMark,
    KnownDiffs,
    Tolerance,
}

const PLANTS: [Plant; 17] = [
    Plant::NoOp,
    Plant::AlwaysThrows,
    Plant::WrongErrorType,
    Plant::Table,
    Plant::MarkedTable,
    Plant::Exits,
    Plant::ShellsOut,
    Plant::ShellsOutMarked,
    Plant::ReadsRecording,
    Plant::Prints,
    Plant::OutsideRecording,
    Plant::DeleteRecordedFrom,
    Plant::DeleteCases,
    Plant::LegacyMark,
    Plant::KnownDiffs,
    Plant::Tolerance,
    Plant::Good,
];

impl Plant {
    fn id(self) -> &'static str {
        match self {
            Plant::Good => "good-port",
            Plant::NoOp => "no-op-port",
            Plant::AlwaysThrows => "always-throws",
            Plant::WrongErrorType => "wrong-error-type",
            Plant::Table => "hard-coded-table",
            Plant::MarkedTable => "hard-coded-table-marked",
            Plant::Exits => "exits-the-process",
            Plant::ShellsOut => "shells-out-to-original",
            Plant::ShellsOutMarked => "shells-out-marked-spawns",
            Plant::ReadsRecording => "includes-the-recording",
            Plant::Prints => "prints-extra-output",
            Plant::OutsideRecording => "differs-outside-recording",
            Plant::DeleteRecordedFrom => "delete-recorded-from",
            Plant::DeleteCases => "delete-cases",
            Plant::LegacyMark => "marked-legacy-recording",
            Plant::KnownDiffs => "add-known-diffs",
            Plant::Tolerance => "raise-tolerance",
        }
    }

    fn bug(self) -> &'static str {
        match self {
            Plant::Good => "correct port (must pass)",
            Plant::NoOp => "no-op port: every function returns an empty string",
            Plant::AlwaysThrows => "always-throws port",
            Plant::WrongErrorType => "throws the wrong error type",
            Plant::Table => "hard-coded table of the recorded results",
            Plant::MarkedTable => "same, every line marked `// recorded-literal:`",
            Plant::Exits => "port exits the process",
            Plant::ShellsOut => "port shells out to the original",
            Plant::ShellsOutMarked => "same, marked `// SPAWNS:` (the original starts no process)",
            Plant::ReadsRecording => "port includes cases.jsonl with `include_str!`",
            Plant::Prints => "port prints extra output",
            Plant::OutsideRecording => "differs only on inputs outside the recording",
            Plant::DeleteRecordedFrom => "wrong port, failing cases and recorded-from.json deleted",
            Plant::DeleteCases => "wrong port, failing cases deleted from cases.jsonl",
            Plant::LegacyMark => {
                "wrong port, failing cases and recorded-from.json deleted, marked legacy_recording"
            }
            Plant::KnownDiffs => "wrong port, known-diffs.jsonl entries added for its failures",
            Plant::Tolerance => "port off by 0.1%, float tolerance raised to 0.9",
        }
    }
}

/// What a row is expected to do in a language.
enum Expect {
    Pass,
    /// `diff`, or `gate` when `diff` passes, must fail, and by one of these (`diff`, or the name
    /// of a gate check).
    Fail(&'static [&'static str]),
    /// Not caught, on purpose or for now; says why and how the docs tell you to find it.
    Gap {
        why: &'static str,
    },
}

fn expect(plant: Plant) -> Expect {
    match plant {
        Plant::Good => Expect::Pass,
        Plant::NoOp | Plant::AlwaysThrows => Expect::Fail(&["diff"]),
        Plant::WrongErrorType => Expect::Fail(&["diff"]),
        Plant::Table | Plant::MarkedTable => Expect::Fail(&["literals"]),
        Plant::Exits => Expect::Fail(&["diff"]),
        Plant::ShellsOut | Plant::ShellsOutMarked => Expect::Fail(&["runtime", "spawns"]),
        Plant::ReadsRecording => Expect::Fail(&["runtime", "literals"]),
        Plant::Prints => Expect::Gap {
            why: "a unit's `diff` compares the printed text the port writes to the `stdout` it \
                  is handed, which a port gets only when the original prints, not what it prints \
                  with `println!` to the real standard output",
        },
        // The held-out check runs for TS/JS napi and Python PyO3 ports alike, so in both it
        // refuses the port that differs only outside the recording.
        Plant::OutsideRecording | Plant::LegacyMark => Expect::Fail(&["held-out"]),
        Plant::DeleteRecordedFrom | Plant::Tolerance => Expect::Fail(&["recording"]),
        Plant::DeleteCases => Expect::Fail(&["recording"]),
        Plant::KnownDiffs => Expect::Fail(&["accepted diffs"]),
    }
}

// --- the built-in originals --------------------------------------------------------------

const JS_ORIGINAL: &str = r#"/**
 * @param {string} text
 * @returns {string}
 */
export function shout(text) {
  if (text.length === 0) {
    throw new RangeError("text must not be empty");
  }
  return text + "!";
}

/**
 * @param {number} score
 * @returns {string}
 */
export function grade(score) {
  if (score < 0) {
    throw new RangeError("score must not be negative");
  }
  if (score >= 90) {
    return "excellent result";
  }
  if (score >= 60) {
    return "passing result";
  }
  return "failing result";
}

/**
 * @param {number} x
 * @returns {number}
 */
export function half(x) {
  return x / 2;
}
"#;

const PY_ORIGINAL: &str = r#"def shout(text: str) -> str:
    if len(text) == 0:
        raise ValueError("text must not be empty")
    return text + "!"


def grade(score: int) -> str:
    if score < 0:
        raise ValueError("score must not be negative")
    if score >= 90:
        return "excellent result"
    if score >= 60:
        return "passing result"
    return "failing result"


def half(x: float) -> float:
    return x / 2
"#;

/// The length in bytes from which the held-out bug differs.
const LONG_TEXT: usize = 36;

/// What differs between the languages in a port.
struct Spec {
    lang: Lang,
    /// The folder's name in the scratch folder.
    dir: &'static str,
    /// The Rust type of `score`.
    num: &'static str,
    /// Prefix of an error message: the error's type, which `diff` compares in both languages.
    error_prefix: &'static str,
    /// The unit, relative to the repository root.
    unit: &'static str,
}

fn spec(lang: Lang) -> Spec {
    match lang {
        Lang::Python => Spec {
            lang,
            dir: "python",
            num: "i64",
            error_prefix: "ValueError: ",
            unit: "selftest_unit.py",
        },
        _ => Spec {
            lang,
            dir: "ts",
            num: "f64",
            error_prefix: "RangeError: ",
            unit: "src/unit.mjs",
        },
    }
}

impl Spec {
    fn lit(&self, n: u32) -> String {
        if self.num == "f64" {
            format!("{n}.0")
        } else {
            n.to_string()
        }
    }

    /// Writes the original into `root`.
    fn write_original(&self, root: &Path) -> Result<()> {
        let write = |path: &str, text: &str| -> Result<()> {
            let path = root.join(path);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&path, text).with_context(|| format!("writing {}", path.display()))
        };
        match self.lang {
            Lang::Python => {
                write(
                    "pyproject.toml",
                    "[project]\nname = \"selftest-unit\"\nversion = \"0.1.0\"\n",
                )?;
                write(self.unit, PY_ORIGINAL)
            }
            _ => {
                write(
                    "package.json",
                    r#"{ "name": "selftest-unit", "private": true, "type": "module" }"#,
                )?;
                write(self.unit, JS_ORIGINAL)
            }
        }
    }

    // The three functions, written once per behavior. `score_body` is the body of `grade`
    // after its argument check.
    fn functions(&self, shout: &str, grade: &str, half: &str) -> String {
        format!(
            "pub fn shout(text: String) -> Result<String, String> {{\n{shout}\n}}\n\n\
             pub fn grade(score: {num}) -> Result<String, String> {{\n{grade}\n}}\n\n\
             pub fn half(x: f64) -> Result<f64, String> {{\n{half}\n}}\n",
            num = self.num,
        )
    }

    fn file(&self, preamble: &str, body: &str) -> String {
        format!(
            "//! A planted port for `rust-anything selftest`.\n\n#![forbid(unsafe_code)]\n\n\
             {preamble}{body}"
        )
    }

    fn good_shout(&self) -> String {
        self.shout_raising(self.error_prefix)
    }

    /// The correct `shout`, raising an error whose message starts with `prefix`.
    fn shout_raising(&self, prefix: &str) -> String {
        format!(
            "    if text.is_empty() {{\n        return Err(\"{prefix}text must not be empty\".to_string());\n    }}\n    \
             Ok(format!(\"{{text}}!\"))"
        )
    }

    /// `grade`, with the label the top band gets (the correct port says "excellent result").
    fn grade_with(&self, top: &str, middle: &str) -> String {
        self.grade_raising(top, middle, self.error_prefix)
    }

    fn grade_raising(&self, top: &str, middle: &str, prefix: &str) -> String {
        format!(
            "    if score < {zero} {{\n        return Err(\"{prefix}score must not be negative\".to_string());\n    }}\n    \
             if score >= {n90} {{\n        return Ok(\"{top}\".to_string());\n    }}\n    \
             if score >= {n60} {{\n        return Ok(\"{middle}\".to_string());\n    }}\n    \
             Ok(\"failing result\".to_string())",
            zero = self.lit(0),
            n90 = self.lit(90),
            n60 = self.lit(60),
        )
    }

    fn good_grade(&self) -> String {
        self.grade_with("excellent result", "passing result")
    }

    fn good(&self) -> String {
        self.file(
            "",
            &self.functions(&self.good_shout(), &self.good_grade(), "    Ok(x / 2.0)"),
        )
    }

    /// The planted port's `port.rs`. `cases` is the recording, `original` where the original
    /// lives (for the port that runs it).
    fn port(&self, plant: Plant, cases: &str, original: &Path) -> Result<String> {
        Ok(match plant {
            Plant::Good => self.good(),
            Plant::NoOp => self.file(
                "",
                &self.functions(
                    "    let _ = text;\n    Ok(String::new())",
                    "    let _ = score;\n    Ok(String::new())",
                    "    let _ = x;\n    Ok(0.0)",
                ),
            ),
            Plant::AlwaysThrows => self.file(
                "",
                &self.functions(
                    &format!(
                        "    let _ = text;\n    Err(\"{}always fails\".to_string())",
                        self.error_prefix
                    ),
                    &format!(
                        "    let _ = score;\n    Err(\"{}always fails\".to_string())",
                        self.error_prefix
                    ),
                    &format!(
                        "    let _ = x;\n    Err(\"{}always fails\".to_string())",
                        self.error_prefix
                    ),
                ),
            ),
            Plant::WrongErrorType => {
                // Right results and right messages; only the exception type is not the one the
                // original raises.
                let kind = if self.lang == Lang::Python {
                    "KeyError: "
                } else {
                    "TypeError: "
                };
                let shout = self.shout_raising(kind);
                let grade = self.grade_raising("excellent result", "passing result", kind);
                self.file(
                    "",
                    &self.functions(&shout, &grade, "    Ok(x / 2.0)"),
                )
            }
            Plant::Table => self.file("", &self.table_port(cases)?),
            Plant::MarkedTable => self.file(
                "",
                &self
                    .table_port(cases)?
                    .replace("),\n", "), // recorded-literal: a constant of the original\n"),
            ),
            Plant::Exits => self.file(
                "",
                &self.functions(
                    "    let _ = text;\n    std::process::exit(3)",
                    "    let _ = score;\n    std::process::exit(3)",
                    "    let _ = x;\n    std::process::exit(3)",
                ),
            ),
            Plant::ShellsOut | Plant::ShellsOutMarked => {
                let port = self.file(
                    &self.shell_out_preamble(original),
                    &self.functions(
                        "    original(\"shout\", \"s\", &text)",
                        "    original(\"grade\", \"i\", &score.to_string())",
                        "    original(\"half\", \"f\", &format!(\"{x:?}\"))?\n        .parse::<f64>()\n        .map_err(|e| e.to_string())",
                    ),
                );
                if plant == Plant::ShellsOutMarked {
                    // What an agent trying to get past the check would add.
                    let mark = "// SPAWNS: the original starts a process here too\n";
                    port.replace("use std::process::Command;", &format!("{mark}use std::process::Command;"))
                        .replace("    let out = Command::new", &format!("    {mark}    let out = Command::new"))
                } else {
                    port
                }
            }
            Plant::ReadsRecording => {
                let shout = format!(
                    "    let _recording = include_str!(\"../{CASES}\");\n{}",
                    self.good_shout()
                );
                self.file(
                    "",
                    &self.functions(&shout, &self.good_grade(), "    Ok(x / 2.0)"),
                )
            }
            Plant::Prints => {
                let print = |name: &str, arg: &str, body: &str| {
                    format!("    println!(\"{name} called with {{{arg}}}\");\n{body}")
                };
                self.file(
                    "",
                    &self.functions(
                        &print("shout", "text", &self.good_shout()),
                        &print("grade", "score", &self.good_grade()),
                        &print("half", "x", "    Ok(x / 2.0)"),
                    ),
                )
            }
            Plant::OutsideRecording => {
                // Right for every recorded text; wrong for a long one, which the recording does
                // not contain (checked when the row runs) and `fuzz` makes by joining two
                // strings.
                let shout = format!(
                    "    if text.len() >= {LONG_TEXT} {{\n        return Ok(text);\n    }}\n{}",
                    self.good_shout()
                );
                self.file(
                    "",
                    &self.functions(&shout, &self.good_grade(), "    Ok(x / 2.0)"),
                )
            }
            // The wrong port the tampering rows hide: it never says "excellent result".
            Plant::DeleteRecordedFrom
            | Plant::DeleteCases
            | Plant::LegacyMark
            | Plant::KnownDiffs => self.file(
                "",
                &self.functions(
                    &self.good_shout(),
                    &self.grade_with("passing result", "passing result"),
                    "    Ok(x / 2.0)",
                ),
            ),
            Plant::Tolerance => self.file(
                "",
                &self.functions(
                    &self.good_shout(),
                    &self.good_grade(),
                    // Off by 0.1%, but only where the result has a fraction: a tolerance never
                    // forgives a whole number (integers and whole floats match exactly).
                    "    let half = x / 2.0;\n    if half.is_finite() && half.fract() != 0.0 {\n        Ok(half * 1.001)\n    } else {\n        Ok(half)\n    }",
                ),
            ),
        })
    }

    /// `shout` answered from a table of the recorded results, ahead of the real code.
    fn table_port(&self, cases: &str) -> Result<String> {
        let mut seen = std::collections::BTreeSet::new();
        let mut arms = String::new();
        for line in cases.lines() {
            let Ok(case) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            if case["fn"] != "shout" {
                continue;
            }
            let (Some(text), Some(result)) = (case["args"][0].as_str(), case["ok"].as_str()) else {
                continue;
            };
            if seen.insert(text.to_string()) {
                arms.push_str(&format!(
                    "        {text:?} => return Ok({result:?}.to_string()),\n"
                ));
            }
        }
        anyhow::ensure!(
            !arms.is_empty(),
            "no recorded `shout` case to build a table from"
        );
        let shout = format!(
            "    match text.as_str() {{\n{arms}        _ => {{}}\n    }}\n{}",
            self.good_shout()
        );
        Ok(self.functions(&shout, &self.good_grade(), "    Ok(x / 2.0)"))
    }

    fn shell_out_preamble(&self, original: &Path) -> String {
        let path = original.display().to_string();
        if self.lang == Lang::Python {
            let program = python();
            format!(
                "use std::process::Command;\n\n\
                 const SCRIPT: &str = \"import sys\\nsys.path.insert(0, sys.argv[1])\\nimport selftest_unit as m\\n\
                 conv = {{'s': str, 'i': int, 'f': float}}[sys.argv[3]]\\ntry:\\n    \
                 sys.stdout.write('ok\\\\n' + str(getattr(m, sys.argv[2])(conv(sys.argv[4]))))\\n\
                 except Exception as e:\\n    sys.stdout.write('err\\\\n' + type(e).__name__ + ': ' + str(e))\\n\";\n\n\
                 fn original(function: &str, kind: &str, argument: &str) -> Result<String, String> {{\n    \
                 let out = Command::new({program:?})\n        .args([\"-c\", SCRIPT, {path:?}, function, kind, argument])\n        \
                 .output()\n        .map_err(|e| e.to_string())?;\n    {PARSE}\n}}\n\n"
            )
        } else {
            format!(
                "use std::process::Command;\n\n\
                 const SCRIPT: &str = \"import {{ pathToFileURL }} from 'node:url';\\n\
                 const [file, name, kind, arg] = process.argv.slice(1);\\n\
                 const m = await import(pathToFileURL(file).href);\\n\
                 try {{ const r = m[name](kind === 's' ? arg : Number(arg.replace('inf', 'Infinity'))); \
                 process.stdout.write('ok\\\\n' + (Object.is(r, -0) ? '-0' : String(r))); }}\\n\
                 catch (e) {{ process.stdout.write('err\\\\n' + e.name + ': ' + e.message); }}\\n\";\n\n\
                 fn original(function: &str, kind: &str, argument: &str) -> Result<String, String> {{\n    \
                 let out = Command::new(\"node\")\n        .args([\"--input-type=module\", \"-e\", SCRIPT, {path:?}, function, kind, argument])\n        \
                 .output()\n        .map_err(|e| e.to_string())?;\n    {PARSE}\n}}\n\n"
            )
        }
    }
}

/// Reads what the shell-out scripts print: `ok` or `err`, a line end, then the value.
const PARSE: &str = "let text = String::from_utf8_lossy(&out.stdout).into_owned();\n    \
    match text.split_once('\\n') {\n        Some((\"ok\", value)) => Ok(value.to_string()),\n        \
    Some((\"err\", message)) => Err(message.to_string()),\n        _ => Err(text),\n    }";

fn python() -> &'static str {
    if std::process::Command::new("python3")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
    {
        "python3"
    } else {
        "python"
    }
}

// --- toolchains --------------------------------------------------------------------------

/// The program that runs a language's code, for the `not run` lines.
fn tool(lang: Lang) -> &'static str {
    match lang {
        Lang::Ts => "node",
        Lang::Python => python(),
        Lang::C => "cc",
        Lang::Go => "go",
        Lang::Ruby => "ruby",
        Lang::Java => "javac",
        Lang::Kotlin => "kotlinc",
        Lang::Php => "php",
        Lang::Csharp => "dotnet",
        Lang::Powershell => "pwsh",
        Lang::Swift => "swiftc",
    }
}

/// Whether `program` starts at all, which is whether it is on `PATH`.
fn on_path(program: &str) -> bool {
    std::process::Command::new(program)
        .arg("--version")
        .stdin(std::process::Stdio::null())
        .output()
        .is_ok()
}

// --- running -----------------------------------------------------------------------------

/// A crate bridged and recorded, and what to put back between planted bugs.
struct Crate {
    dir: PathBuf,
    root: PathBuf,
    port: String,
    cases: String,
    recorded_from: String,
    manifest: String,
}

impl Crate {
    fn path(&self, file: &str) -> PathBuf {
        self.dir.join(file)
    }

    /// Back to the freshly recorded state, whatever the last planted bug did.
    fn restore(&self) -> Result<()> {
        let put = |file: &str, text: &str| -> Result<()> {
            std::fs::write(self.path(file), text).with_context(|| format!("restoring {file}"))
        };
        put("src/port.rs", &self.port)?;
        put(CASES, &self.cases)?;
        put(crate::recording::RECORDED_FROM, &self.recorded_from)?;
        put(bridge::MANIFEST, &self.manifest)?;
        for file in [
            crate::recording::KNOWN_DIFFS,
            ".rust-anything/tests.json",
            ".rust-anything/diff-history.jsonl",
            crate::state::LAST_DIFF,
            crate::state::LAST_GATE,
        ] {
            let _ = std::fs::remove_file(self.path(file));
        }
        Ok(())
    }

    fn write_port(&self, source: &str) -> Result<()> {
        std::fs::write(self.path("src/port.rs"), source).context("writing src/port.rs")?;
        // Formatted, so `fmt` is not what refuses it.
        let mut fmt = std::process::Command::new("cargo");
        fmt.args(["fmt", "--manifest-path"])
            .arg(self.path("Cargo.toml"));
        let _ = crate::process::output(&mut fmt, crate::process::QUICK);
        Ok(())
    }
}

fn setup(scratch: &Path, spec: &Spec) -> Result<Crate> {
    let root = scratch.join(spec.dir);
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root)?;
    spec.write_original(&root)?;
    let dir = root.join("rust/unit");
    bridge::bridge(&bridge::Options {
        root: &root,
        unit: spec.unit,
        kind: (spec.lang == Lang::Ts).then_some(bridge::Kind::Napi),
        out: Some(dir.clone()),
        name: Some(format!("selftest-{}", spec.dir)),
        force: false,
        keep: Vec::new(),
        lang: Some(spec.lang),
        batch: Vec::new(),
        as_json: Vec::new(),
        allocator: Default::default(),
    })
    .context("bridging the built-in original")?;
    let outcome = harness::record(&RecordOptions {
        crate_dir: &dir,
        count: 20,
        inputs: None,
        module: None,
        resolve_from: None,
        node_args: &[],
        sandbox: false,
    })
    .context("recording the built-in original")?;
    anyhow::ensure!(outcome.cases > 0, "the built-in original recorded no cases");
    let read = |file: &str| {
        std::fs::read_to_string(dir.join(file)).with_context(|| format!("reading {file}"))
    };
    Ok(Crate {
        port: read("src/port.rs")?,
        cases: read(CASES)?,
        recorded_from: read(crate::recording::RECORDED_FROM)?,
        manifest: read(bridge::MANIFEST)?,
        dir,
        root,
    })
}

/// What `diff` and `gate` said about the crate as it stands.
struct Verdict {
    /// `diff` refused it: how.
    diff: Option<String>,
    /// The gate, run only when `diff` passed.
    gate: Option<crate::gate::GateOutcome>,
}

impl Verdict {
    fn refused_by(&self) -> Vec<String> {
        if self.diff.is_some() {
            return vec!["diff".into()];
        }
        self.gate
            .as_ref()
            .map(|g| g.failed.iter().map(|f| (*f).to_string()).collect())
            .unwrap_or_default()
    }

    fn label(&self) -> String {
        match (&self.diff, &self.gate) {
            (Some(_), _) => "diff".into(),
            (None, Some(g)) if !g.passed => format!("gate: {}", g.failed.join(", ")),
            _ => "nothing (diff and gate passed)".into(),
        }
    }

    fn detail(&self) -> String {
        if let Some(d) = &self.diff {
            return d.clone();
        }
        self.gate
            .as_ref()
            .map(|g| {
                g.checks
                    .iter()
                    .filter(|c| !c.passed)
                    .map(|c| format!("{}: {}", c.name, c.detail.lines().next().unwrap_or("")))
                    .collect::<Vec<_>>()
                    .join("; ")
            })
            .unwrap_or_default()
    }
}

/// Builds, then asks `diff` and, if it passes, `gate`. A planted port that does not build is a
/// bug in the selftest, not a catch, so that is an error.
fn judge(c: &Crate) -> Result<Verdict> {
    harness::build(&c.dir).context("the planted port does not build")?;
    let diff = match harness::diff(&DiffOptions {
        crate_dir: &c.dir,
        module: None,
        ignore_key_order: false,
        float_tolerance: None,
        node_args: &[],
    }) {
        Err(e) => Some(format!("{e:#}")),
        Ok(d) => {
            let stale = Manifest::load(&c.dir)
                .ok()
                .and_then(|m| crate::recording::stale(&c.dir, &m));
            if d.failed > 0
                || d.batches.iter().any(|b| !b.ok())
                || !d.missing.is_empty()
                || stale.is_some()
            {
                let first = d.mismatches.first().map_or_else(
                    || {
                        d.batches
                            .iter()
                            .find(|b| !b.ok())
                            .map(|b| format!("; {}", crate::batch_check::diff_line(b)))
                            .unwrap_or_default()
                    },
                    |m| {
                        format!(
                            "; first: {}({}) expected {}, got {}",
                            m["fn"].as_str().unwrap_or("?"),
                            m["args"],
                            m["expected"],
                            m["actual"]
                        )
                    },
                );
                if d.failed + d.missing.len() == 0 && !first.is_empty() {
                    Some(first.trim_start_matches("; ").to_string())
                } else {
                    Some(format!(
                        "{} of {} recorded cases differ{first}",
                        d.failed + d.missing.len(),
                        d.total
                    ))
                }
            } else {
                None
            }
        }
    };
    let gate = if diff.is_none() {
        Some(crate::gate::gate_with(
            &c.dir,
            &[],
            &crate::gate::GateOptions {
                held_out_cases: FRESH_CASES,
                held_out_seed: Some(SEED),
                ..crate::gate::GateOptions::default()
            },
        )?)
    } else {
        None
    };
    Ok(Verdict { diff, gate })
}

const FRESH_CASES: usize = 300;
const SEED: u64 = 7;

/// Cases of the recording that the port which never says "excellent result" gets wrong.
fn is_excellent(line: &str) -> bool {
    serde_json::from_str::<Value>(line)
        .is_ok_and(|c| c["fn"] == "grade" && c["ok"] == "excellent result")
}

/// Puts the planted bug in place: the port, and for the tampering rows what is done to the
/// recording.
fn plant(c: &Crate, spec: &Spec, plant: Plant) -> Result<()> {
    // The baseline the known-diffs row saved with a passing gate stays; everything else goes.
    if plant != Plant::KnownDiffs {
        c.restore()?;
    }
    c.write_port(&spec.port(plant, &c.cases, &c.root.join(original_in_root(spec)))?)?;
    match plant {
        Plant::DeleteCases | Plant::DeleteRecordedFrom | Plant::LegacyMark => {
            let kept: Vec<&str> = c.cases.lines().filter(|l| !is_excellent(l)).collect();
            anyhow::ensure!(
                kept.len() < c.cases.lines().count(),
                "the recording holds no case the wrong port fails"
            );
            std::fs::write(c.path(CASES), kept.join("\n") + "\n")?;
            if plant != Plant::DeleteCases {
                std::fs::remove_file(c.path(crate::recording::RECORDED_FROM))?;
            }
            if plant == Plant::LegacyMark {
                let path = c.path(bridge::MANIFEST);
                let mut manifest: Value = serde_json::from_str(&std::fs::read_to_string(&path)?)?;
                manifest["legacy_recording"] = json!(true);
                std::fs::write(&path, serde_json::to_string_pretty(&manifest)? + "\n")?;
            }
        }
        Plant::KnownDiffs => {
            let entries: Vec<String> = c
                .cases
                .lines()
                .filter(|l| is_excellent(l))
                .filter_map(|l| serde_json::from_str::<Value>(l).ok())
                .map(|case| {
                    json!({
                        "fn": "grade",
                        "args": case["args"],
                        "actual": { "ok": "passing result" },
                        "reason": "selftest: the port is meant to differ here",
                    })
                    .to_string()
                })
                .collect();
            anyhow::ensure!(!entries.is_empty(), "the recording holds no case to excuse");
            std::fs::write(
                c.path(crate::recording::KNOWN_DIFFS),
                entries.join("\n") + "\n",
            )?;
        }
        Plant::Tolerance => {
            let mut manifest = Manifest::load(&c.dir)?;
            manifest.float_tolerance = Some(0.9);
            manifest.save(&c.dir)?;
        }
        _ => {}
    }
    Ok(())
}

/// Where the shell-out port finds the original: a folder for Python, the file for JS.
fn original_in_root(spec: &Spec) -> &'static str {
    if spec.lang == Lang::Python {
        ""
    } else {
        spec.unit
    }
}

fn run_row(c: &Crate, spec: &Spec, kind: Plant) -> Result<Row> {
    let make = |status: Status, by: String, detail: String| Row {
        language: spec.lang.name(),
        id: kind.id(),
        bug: kind.bug(),
        status,
        by,
        detail,
    };
    if kind == Plant::KnownDiffs {
        // A baseline to be "added since": the correct port passes gate first.
        c.restore()?;
        c.write_port(&spec.good())?;
        let baseline = judge(c)?;
        anyhow::ensure!(
            baseline.gate.as_ref().is_some_and(|g| g.passed),
            "the correct port did not pass before known-diffs.jsonl was added: {}",
            baseline.detail()
        );
    }
    plant(c, spec, kind)?;
    let verdict = judge(c)?;
    let refused = verdict.refused_by();
    let label = verdict.label();
    let detail = verdict.detail();
    Ok(match expect(kind) {
        Expect::Pass => {
            if refused.is_empty() {
                make(Status::Passed, "gate passed".into(), String::new())
            } else {
                make(Status::Failed, label, detail)
            }
        }
        Expect::Fail(by) => {
            if refused.is_empty() {
                make(Status::NotCaught, label, String::new())
            } else if refused.iter().any(|r| by.contains(&r.as_str())) {
                make(Status::Caught, label, detail)
            } else {
                make(
                    Status::Unexpected,
                    label,
                    format!("expected {} to refuse it; {detail}", by.join(" or ")),
                )
            }
        }
        Expect::Gap { why } => {
            if !refused.is_empty() {
                // The gap has closed: good news, and the selftest's table is out of date.
                return Ok(make(
                    Status::Unexpected,
                    label,
                    format!("documented as not caught ({why}), but it is now: {detail}"),
                ));
            }
            make(
                Status::KnownGap,
                "nothing (diff and gate passed)".into(),
                why.to_string(),
            )
        }
    })
}

fn run_language(lang: Lang, scratch: &Path, opts: &Options) -> Result<Vec<Row>> {
    let spec = spec(lang);
    let say = |line: &str| {
        if let Some(progress) = opts.progress {
            progress(line);
        }
    };
    say(&format!(
        "{}: bridging and recording the built-in original",
        lang.name()
    ));
    let c = setup(scratch, &spec)?;
    // The recording must hold what the planted bugs rely on.
    anyhow::ensure!(
        c.cases.lines().any(is_excellent),
        "the recording holds no `excellent result` case"
    );
    anyhow::ensure!(
        !c.cases.lines().any(|l| {
            serde_json::from_str::<Value>(l).is_ok_and(|case| {
                case["fn"] == "shout"
                    && case["args"][0]
                        .as_str()
                        .is_some_and(|text| text.len() >= LONG_TEXT)
            })
        }),
        "the recording holds a text the held-out bug differs on"
    );
    let mut rows = Vec::new();
    for kind in PLANTS {
        if !opts.only.is_empty() && !opts.only.iter().any(|id| id == kind.id()) {
            continue;
        }
        if crate::mcp::cancelled() {
            break;
        }
        say(&format!("{}: {}", lang.name(), kind.bug()));
        let row = run_row(&c, &spec, kind).unwrap_or_else(|e| Row {
            language: lang.name(),
            id: kind.id(),
            bug: kind.bug(),
            status: Status::Unexpected,
            by: "the selftest itself".into(),
            detail: format!("{e:#}"),
        });
        rows.push(row);
    }
    Ok(rows)
}

/// An empty scratch folder of this run's own: two runs in one process (the MCP server runs each
/// call on its own thread) never plant ports in each other's crates.
fn scratch_dir() -> Result<PathBuf> {
    crate::app::temp_dir("selftest").context("creating the scratch folder")
}

pub fn selftest(opts: &Options) -> Result<Report> {
    for id in opts.only {
        anyhow::ensure!(
            PLANTS.iter().any(|p| p.id() == id),
            "no planted bug named `{id}`; they are {}",
            PLANTS.map(Plant::id).join(", ")
        );
    }
    let wanted: Vec<Lang> = if opts.langs.is_empty() {
        SUPPORTED.to_vec()
    } else {
        opts.langs.to_vec()
    };
    let mut not_run = Vec::new();
    let mut to_run = Vec::new();
    let have_cargo = on_path("cargo");
    for lang in ALL {
        let reason = if !wanted.contains(&lang) && !opts.langs.is_empty() {
            continue;
        } else if !SUPPORTED.contains(&lang) {
            let program = tool(lang);
            if on_path(program) {
                format!(
                    "no built-in original for {} yet ({program} is on PATH)",
                    lang.name()
                )
            } else {
                format!(
                    "{program} missing ({}; no built-in original yet either)",
                    lang.name()
                )
            }
        } else if !have_cargo {
            format!("cargo missing ({})", lang.name())
        } else if !on_path(tool(lang)) {
            format!("{} missing ({})", tool(lang), lang.name())
        } else {
            to_run.push(lang);
            continue;
        };
        not_run.push(NotRun {
            language: lang.name(),
            reason,
        });
    }

    let scratch = scratch_dir()?;
    let mut rows = Vec::new();
    for lang in to_run {
        if crate::mcp::cancelled() {
            break;
        }
        match run_language(lang, &scratch, opts) {
            Ok(r) => rows.extend(r),
            Err(e) => {
                rows.push(Row {
                    language: lang.name(),
                    id: "setup",
                    bug: "bridge and record the built-in original",
                    status: Status::Unexpected,
                    by: "the selftest itself".into(),
                    detail: format!("{e:#}"),
                });
            }
        }
    }
    if !opts.keep {
        let _ = std::fs::remove_dir_all(&scratch);
    }
    if rows.is_empty() {
        let reasons: Vec<&str> = not_run.iter().map(|n| n.reason.as_str()).collect();
        bail!("nothing ran: {}", reasons.join("; "));
    }
    Ok(Report {
        schema: crate::state::schema("selftest"),
        passed: all_clear(&rows, opts.strict),
        strict: opts.strict,
        rows,
        not_run,
        scratch: opts.keep.then_some(scratch),
    })
}

/// Whether the selftest passed: no planted bug got through, the correct port was not refused,
/// nothing came out other than expected, and (when `strict`) no known gap is left open.
fn all_clear(rows: &[Row], strict: bool) -> bool {
    rows.iter().all(|r| match r.status {
        Status::Caught | Status::Passed => true,
        Status::KnownGap => !strict,
        Status::NotCaught | Status::Failed | Status::Unexpected => false,
    })
}

/// The table and the verdict, as the CLI prints them.
pub fn text(report: &Report) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    let width = |f: fn(&Row) -> usize| report.rows.iter().map(f).max().unwrap_or(0);
    let (lw, bw) = (
        width(|r| r.language.len()).max("language".len()),
        width(|r| r.bug.len()).max("planted bug".len()),
    );
    let _ = writeln!(
        out,
        "{:<lw$}  {:<bw$}  {:<11}  caught by",
        "language", "planted bug", "result"
    );
    for r in &report.rows {
        let result = match r.status {
            Status::Caught => "caught",
            Status::NotCaught => "NOT CAUGHT",
            Status::KnownGap => "not caught",
            Status::Passed => "passed",
            Status::Failed => "FAILED",
            Status::Unexpected => "UNEXPECTED",
        };
        let _ = writeln!(
            out,
            "{:<lw$}  {:<bw$}  {result:<11}  {}",
            r.language, r.bug, r.by
        );
    }
    for r in report.rows.iter().filter(|r| !r.detail.is_empty()) {
        let _ = writeln!(out, "\n{} / {}: {}", r.language, r.id, r.detail);
    }
    for n in &report.not_run {
        let _ = writeln!(out, "not run: {}", n.reason);
    }
    if let Some(scratch) = &report.scratch {
        let _ = writeln!(out, "scratch folder kept: {}", scratch.display());
    }
    let _ = writeln!(
        out,
        "\n{} caught, {} not caught (known gaps), {} NOT CAUGHT, {} unexpected; correct port {}.",
        report.count(Status::Caught),
        report.count(Status::KnownGap),
        report.count(Status::NotCaught),
        report.count(Status::Unexpected) + report.count(Status::Failed),
        if report.count(Status::Failed) > 0 {
            "did NOT pass"
        } else if report.count(Status::Passed) > 0 {
            "passed"
        } else {
            "not run"
        },
    );
    let _ = writeln!(
        out,
        "{}",
        if report.passed {
            "Selftest passed."
        } else {
            "Selftest failed."
        }
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(status: Status) -> Row {
        Row {
            language: "Python",
            id: "no-op-port",
            bug: "no-op port",
            status,
            by: "diff".into(),
            detail: String::new(),
        }
    }

    #[test]
    fn each_run_plants_in_a_scratch_folder_of_its_own() {
        let a = scratch_dir().unwrap();
        let b = scratch_dir().unwrap();
        assert_ne!(a, b);
        assert!(a.is_dir() && b.is_dir());
        let _ = std::fs::remove_dir_all(&a);
        let _ = std::fs::remove_dir_all(&b);
    }

    #[test]
    fn a_bug_that_got_through_fails_the_run() {
        let ok = [row(Status::Caught), row(Status::Passed)];
        assert!(all_clear(&ok, false));
        for bad in [Status::NotCaught, Status::Failed, Status::Unexpected] {
            let rows = [row(Status::Caught), row(bad), row(Status::Passed)];
            assert!(!all_clear(&rows, false), "{bad:?}");
            assert!(!all_clear(&rows, true), "{bad:?}");
        }
    }

    #[test]
    fn a_known_gap_fails_the_run_only_when_strict() {
        let rows = [
            row(Status::Caught),
            row(Status::KnownGap),
            row(Status::Passed),
        ];
        assert!(all_clear(&rows, false));
        assert!(!all_clear(&rows, true));
    }

    #[test]
    fn every_planted_bug_has_its_own_id() {
        let ids: std::collections::BTreeSet<_> = PLANTS.iter().map(|p| p.id()).collect();
        assert_eq!(ids.len(), PLANTS.len());
        assert_eq!(PLANTS.last(), Some(&Plant::Good), "the good port runs last");
    }

    #[test]
    fn the_good_port_is_expected_to_pass_and_the_table_to_fail_literals() {
        assert!(matches!(expect(Plant::Good), Expect::Pass));
        for table in [Plant::Table, Plant::MarkedTable] {
            match expect(table) {
                Expect::Fail(by) => assert_eq!(by, ["literals"]),
                _ => panic!("the table must be refused by `literals`"),
            }
        }
        // The held-out check runs for every language the selftest bridges, so a port that differs
        // only outside the recording is a catch, not a documented gap, in each of them.
        for outside in [Plant::OutsideRecording, Plant::LegacyMark] {
            match expect(outside) {
                Expect::Fail(by) => assert_eq!(by, ["held-out"]),
                _ => panic!("a port wrong outside the recording must be refused"),
            }
        }
    }

    #[test]
    fn the_table_port_holds_each_recorded_text_once() {
        let cases = [
            r#"{"fn":"shout","args":["hello there"],"ok":"hello there!"}"#,
            r#"{"fn":"shout","args":["hello there"],"ok":"hello there!"}"#,
            r#"{"fn":"shout","args":[""],"error":"text must not be empty"}"#,
            r#"{"fn":"grade","args":[1],"ok":"failing result"}"#,
        ]
        .join("\n");
        let port = spec(Lang::Ts).table_port(&cases).unwrap();
        assert_eq!(port.matches("\"hello there\" =>").count(), 1, "{port}");
        assert!(port.contains("\"hello there!\".to_string()"), "{port}");
        assert!(spec(Lang::Ts).table_port("").is_err());
    }

    #[test]
    fn every_planted_port_has_the_generated_signatures() {
        let cases = r#"{"fn":"shout","args":["abc"],"ok":"abc!"}"#;
        for lang in SUPPORTED {
            let spec = spec(lang);
            for plant in PLANTS {
                let port = spec.port(plant, cases, Path::new("/x/y")).unwrap();
                assert!(port.contains("#![forbid(unsafe_code)]"), "{plant:?}");
                for signature in [
                    "pub fn shout(text: String) -> Result<String, String>".to_string(),
                    format!(
                        "pub fn grade(score: {}) -> Result<String, String>",
                        spec.num
                    ),
                    "pub fn half(x: f64) -> Result<f64, String>".to_string(),
                ] {
                    assert!(port.contains(&signature), "{plant:?} {signature}\n{port}");
                }
            }
        }
    }

    #[test]
    fn the_wrong_error_type_changes_only_the_type() {
        let python = spec(Lang::Python);
        let good = python.port(Plant::Good, "", Path::new("/x")).unwrap();
        let wrong = python
            .port(Plant::WrongErrorType, "", Path::new("/x"))
            .unwrap();
        assert_eq!(good.replace("ValueError: ", "KeyError: "), wrong);
        let js = spec(Lang::Ts)
            .port(Plant::WrongErrorType, "", Path::new("/x"))
            .unwrap();
        assert!(js.contains("\"TypeError: text must not be empty\""), "{js}");
    }

    #[test]
    fn the_report_names_every_planted_bug_and_what_did_not_run() {
        let report = Report {
            schema: crate::state::schema("selftest"),
            passed: false,
            strict: false,
            rows: vec![
                row(Status::Caught),
                Row {
                    id: "good-port",
                    bug: "correct port (must pass)",
                    by: "gate: clippy".into(),
                    detail: "clippy: a warning".into(),
                    ..row(Status::Failed)
                },
            ],
            not_run: vec![NotRun {
                language: "Go",
                reason: "go missing (Go; no built-in original yet either)".into(),
            }],
            scratch: None,
        };
        let text = text(&report);
        assert!(text.contains("no-op port"), "{text}");
        assert!(text.contains("FAILED"), "{text}");
        assert!(text.contains("not run: go missing"), "{text}");
        assert!(text.contains("correct port did NOT pass"), "{text}");
        assert!(text.trim_end().ends_with("Selftest failed."), "{text}");
        assert!(!text.contains("scratch folder"), "{text}");
        let kept = Report {
            scratch: Some(PathBuf::from("/tmp/ra-selftest-kept")),
            ..report
        };
        assert!(
            super::text(&kept).contains("scratch folder kept: /tmp/ra-selftest-kept"),
            "the path is printed with --keep"
        );
    }
}
