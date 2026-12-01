//! Le journal des décisions: `rust/DECISIONS.md`, où chaque `waive` et chaque `attest` laisse une
//! section au format du projet (`## ADR-007: titre`, `Status`, `Context`, `Decision`,
//! `Consequences`). Le numéro est le plus grand `## ADR-NNN` du fichier plus un, sans jamais
//! renuméroter; une décision écrite à la main compte comme une autre.
//!
//! Un titre est une ligne `## ADR-NNN` hors d'un bloc de code (``` ou ~~~): ce qu'un exemple cite
//! dans un bloc n'est pas une décision. La section d'un ADR va de son titre au titre `## ` suivant,
//! lui aussi hors d'un bloc de code; c'est elle que lit la vérification d'une décision (elle doit
//! nommer ce qu'elle décide).

use std::path::Path;
use std::sync::LazyLock;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Result, bail};
use regex::Regex;

use super::super::evidence::{Opened, open};

/// Le journal des décisions, depuis la racine du dépôt.
pub const ADR_FILE: &str = "rust/DECISIONS.md";

/// Un titre de décision: `## ADR-012: ...` ou `## ADR-012`, au début d'une ligne.
static TITLE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^## (ADR-(\d+))(?:[:\s]|$)").expect("a valid pattern"));

/// Le texte du journal sous la garde des fichiers du dépôt: absent donne `None`; un lien qui sort
/// du dépôt, un dossier ou un fichier illisible est une erreur.
pub(super) fn read(root: &Path) -> Result<Option<String>> {
    match open(root, ADR_FILE) {
        Opened::Absent => Ok(None),
        Opened::Refused(why) => bail!("{ADR_FILE} is not opened: {why}"),
        Opened::Text(text) => Ok(Some(text)),
    }
}

/// Une section titrée du journal.
struct Section {
    number: u64,
    /// La ligne du titre, à partir de 1.
    line: usize,
    /// Le titre et tout ce qui suit jusqu'au titre `## ` suivant.
    text: String,
}

/// Les sections titrées d'un texte, dans l'ordre. Une ligne dans un bloc de code n'est ni un titre
/// ni la fin d'une section.
pub(super) struct Journal {
    sections: Vec<Section>,
    /// Le texte finit dans un bloc de code que rien ne ferme.
    unclosed: bool,
}

/// Une ligne de barrière de bloc de code: son caractère, sa longueur et ce qui suit. Au plus trois
/// espaces devant, sinon c'est un bloc indenté et non une barrière.
fn fence(line: &str) -> Option<(char, usize, &str)> {
    let trimmed = line.trim_start_matches(' ');
    if line.len() - trimmed.len() > 3 {
        return None;
    }
    let ch = trimmed.chars().next().filter(|c| matches!(c, '`' | '~'))?;
    let run = trimmed.chars().take_while(|c| *c == ch).count();
    (run >= 3).then(|| (ch, run, &trimmed[run..]))
}

/// Ajoute `line` à la section en cours, quand il y en a une.
fn append(sections: &mut [Section], current: bool, line: &str) {
    if let Some(last) = sections.last_mut().filter(|_| current) {
        last.text.push_str(line);
        last.text.push('\n');
    }
}

impl Journal {
    pub(super) fn parse(text: &str) -> Self {
        let mut sections: Vec<Section> = Vec::new();
        // La barrière ouverte: son caractère et sa longueur.
        let mut open_fence: Option<(char, usize)> = None;
        let mut current = false;
        for (i, line) in text.lines().enumerate() {
            if let Some((ch, len)) = open_fence {
                // Seule une barrière du même caractère, au moins aussi longue et sans rien
                // derrière, ferme le bloc.
                if fence(line)
                    .is_some_and(|(c, n, rest)| c == ch && n >= len && rest.trim().is_empty())
                {
                    open_fence = None;
                }
                append(&mut sections, current, line);
                continue;
            }
            if let Some((ch, len, rest)) = fence(line)
                && !(ch == '`' && rest.contains('`'))
            {
                open_fence = Some((ch, len));
                append(&mut sections, current, line);
                continue;
            }
            // Un titre de niveau 1 ferme aussi la section en cours.
            if line == "#" || line.starts_with("# ") {
                current = false;
                continue;
            }
            if line == "##" || line.starts_with("## ") {
                current = false;
                if let Some(c) = TITLE.captures(line) {
                    sections.push(Section {
                        number: c[2].parse::<u64>().unwrap_or(u64::MAX),
                        line: i + 1,
                        text: format!("{line}\n"),
                    });
                    current = true;
                }
                continue;
            }
            append(&mut sections, current, line);
        }
        Self {
            sections,
            unclosed: open_fence.is_some(),
        }
    }

    /// Les lignes des titres de `id`: vide si l'ADR n'est pas titré, deux ou plus s'il l'est deux
    /// fois.
    /// Les numéros se comparent par valeur: `ADR-007` et `ADR-0007` sont le même ADR.
    pub(super) fn lines_of(&self, id: &str) -> Vec<usize> {
        let Some(number) = number_of(id) else {
            return Vec::new();
        };
        self.sections
            .iter()
            .filter(|s| s.number == number)
            .map(|s| s.line)
            .collect()
    }

    /// La section de `id`, quand un seul titre la porte (numéros comparés par valeur).
    pub(super) fn section(&self, id: &str) -> Option<&str> {
        let number = number_of(id)?;
        let mut found = self.sections.iter().filter(|s| s.number == number);
        let first = found.next()?;
        found.next().is_none().then_some(first.text.as_str())
    }
}

/// Le numéro d'un identifiant `ADR-NNN` (autant de chiffres qu'on veut), ou `None` si ce n'en est
/// pas un. Un numéro trop grand pour tenir donne le même repli que dans `Journal::parse`.
fn number_of(id: &str) -> Option<u64> {
    let digits = id.strip_prefix("ADR-")?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some(digits.parse::<u64>().unwrap_or(u64::MAX))
}

/// Avant d'écrire: le journal composé, relu avec le lecteur, doit montrer le nouvel ADR une fois et
/// le montrer nommant chaque chose que sa décision cite (la règle que la lecture des décisions
/// applique). Sinon l'écriture produirait un ADR que sa propre lecture ne voit pas: erreur, et
/// rien n'est écrit.
pub(super) fn verify(
    existing: Option<&str>,
    composed: &str,
    id: &str,
    decided: &[&str],
) -> Result<()> {
    if Journal::parse(existing.unwrap_or_default()).unclosed {
        bail!(
            "{ADR_FILE} ends inside a code block that is not closed: close the block (a line with ``` or ~~~), then run the command again; nothing was written"
        );
    }
    let journal = Journal::parse(composed);
    let lines = journal.lines_of(id);
    let Some(section) = journal.section(id) else {
        bail!(
            "{id} would be titled {} times in {ADR_FILE} once written, so it would not be read back: fix the journal, then run the command again; nothing was written",
            lines.len()
        );
    };
    if let Some(missing) = decided.iter().find(|what| !names(section, what)) {
        bail!(
            "{id} would not name `{missing}` in {ADR_FILE} once written, so the decision would not hold: fix the journal, then run the command again; nothing was written"
        );
    }
    Ok(())
}

/// Le journal du dépôt `root` (absent donne un journal vide), sous la garde des fichiers.
pub(super) fn journal(root: &Path) -> Result<Journal> {
    Ok(Journal::parse(&read(root)?.unwrap_or_default()))
}

/// Une section nomme `thing` quand elle l'écrit entre accents graves: c'est ce qu'écrivent `waive`
/// et `attest`, et la forme qui ne se confond pas avec un identifiant plus long.
pub(super) fn names(section: &str, thing: &str) -> bool {
    section.contains(&format!("`{thing}`"))
}

/// Le prochain identifiant: le plus grand numéro des titres plus un, sur trois chiffres au moins.
/// Un numéro titré deux fois ne change rien: le nouveau est toujours au-delà du plus grand.
pub(super) fn next_id(text: Option<&str>) -> String {
    let largest = Journal::parse(text.unwrap_or_default())
        .sections
        .iter()
        .map(|s| s.number)
        .max()
        .unwrap_or(0);
    format!("ADR-{:03}", largest.saturating_add(1))
}

/// Ce qu'une section raconte; chaque champ est une ou plusieurs lignes.
pub(super) struct Record<'a> {
    pub title: &'a str,
    pub context: &'a str,
    pub decision: &'a str,
    pub consequences: &'a str,
}

/// Le journal une fois la section ajoutée. Un journal absent commence par un titre; la section
/// suit toujours une ligne vide, quelle que soit la fin du texte existant.
pub(super) fn with_section(existing: Option<&str>, id: &str, date: &str, rec: &Record) -> String {
    let mut out = match existing {
        Some(text) => text.trim_end_matches('\n').to_string(),
        None => "# Decisions".to_string(),
    };
    out.push_str(&format!(
        "\n\n## {id}: {}\nStatus: accepted ({date})\nContext: {}\nDecision: {}\nConsequences: {}\n",
        rec.title, rec.context, rec.decision, rec.consequences
    ));
    out
}

/// La date du jour, en UTC, au format `AAAA-MM-JJ`.
pub(super) fn today() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    date_of(secs)
}

/// La date UTC de `secs` secondes après l'époque Unix.
pub(super) fn date_of(secs: u64) -> String {
    let (year, month, day) = civil_from_days(i64::try_from(secs / 86_400).unwrap_or(0));
    format!("{year:04}-{month:02}-{day:02}")
}

/// Le calendrier grégorien d'un nombre de jours depuis le 1er janvier 1970 (l'algorithme de
/// Howard Hinnant: des périodes de 400 ans, qui commencent en mars).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = (day_of_year - (153 * shifted_month + 2) / 5 + 1) as u32;
    let month = (if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    }) as u32;
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

/// Une date écrite `AAAA-MM-JJ` qui existe au calendrier (les années bissextiles comprises).
pub(super) fn is_date(text: &str) -> bool {
    let parts: Vec<&str> = text.split('-').collect();
    let [y, m, d] = parts[..] else {
        return false;
    };
    if y.len() != 4 || m.len() != 2 || d.len() != 2 {
        return false;
    }
    let (Ok(y), Ok(m), Ok(d)) = (y.parse::<i64>(), m.parse::<u32>(), d.parse::<u32>()) else {
        return false;
    };
    let leap = (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
    let days = match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return false,
    };
    (1..=days).contains(&d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_come_from_the_unix_epoch_in_utc() {
        assert_eq!(date_of(0), "1970-01-01");
        assert_eq!(date_of(86_399), "1970-01-01");
        assert_eq!(date_of(86_400), "1970-01-02");
        // Le jour bissextile, une fin d'année et le premier jour de la suivante.
        assert_eq!(date_of(951_782_400), "2000-02-29");
        assert_eq!(date_of(1_704_067_199), "2023-12-31");
        assert_eq!(date_of(1_704_067_200), "2024-01-01");
        assert_eq!(date_of(1_709_164_800), "2024-02-29");
        assert_eq!(date_of(1_709_251_200), "2024-03-01");
        // Le jour où ce module a été écrit.
        assert_eq!(date_of(1_795_651_200), "2026-11-26");
    }

    #[test]
    fn a_date_is_valid_only_when_the_calendar_has_it() {
        for ok in ["2026-11-26", "2024-02-29", "2000-02-29", "1999-12-31"] {
            assert!(is_date(ok), "{ok}");
        }
        for bad in [
            "2026-02-29",
            "1900-02-29",
            "2026-13-01",
            "2026-00-10",
            "2026-04-31",
            "2026-4-1",
            "26-04-01",
            "2026/04/01",
            "2026-04-01 ",
            "",
        ] {
            assert!(!is_date(bad), "{bad}");
        }
    }

    #[test]
    fn the_next_number_follows_the_largest_one_and_never_renumbers() {
        assert_eq!(next_id(None), "ADR-001");
        assert_eq!(next_id(Some("# Decisions\n")), "ADR-001");
        let text = "# D\n\n## ADR-002: b\n\n## ADR-009: a\n\n## ADR-004: c\n";
        assert_eq!(next_id(Some(text)), "ADR-010");
        // Quatre chiffres et un titre sans deux-points comptent; un titre plus profond ou une
        // mention ne comptent pas.
        let wide = "## ADR-0999: x\n## ADR-1000\n### ADR-5000: nested\ntext ## ADR-7000: inline\n";
        assert_eq!(next_id(Some(wide)), "ADR-1001");
    }

    #[test]
    fn a_number_titled_twice_still_gives_the_largest_plus_one() {
        let text = "## ADR-003: a\n\n## ADR-007: b\n\n## ADR-007: c\n";
        assert_eq!(next_id(Some(text)), "ADR-008");
        assert_eq!(Journal::parse(text).lines_of("ADR-007"), [3, 5]);
        assert!(Journal::parse(text).section("ADR-007").is_none());
        assert!(Journal::parse(text).section("ADR-003").is_some());
    }

    #[test]
    fn titles_are_read_at_the_start_of_a_line_only() {
        let text =
            "## ADR-001: a\nsee ## ADR-002: b\n### ADR-003: c\n## ADR-004: d\n## ADR-0050x\n";
        let journal = Journal::parse(text);
        let found: Vec<&str> = ["ADR-001", "ADR-002", "ADR-003", "ADR-004", "ADR-0050x"]
            .into_iter()
            .filter(|id| !journal.lines_of(id).is_empty())
            .collect();
        assert_eq!(found, ["ADR-001", "ADR-004"]);
    }

    #[test]
    fn a_title_inside_a_code_block_is_not_a_title() {
        let text = "# D\n\n## ADR-001: real\nbody\n\n```md\n## ADR-009: example\n```\n\n~~~\n## ADR-010: tilde example\n~~~\n\n## ADR-002: second\n";
        let journal = Journal::parse(text);
        assert!(journal.lines_of("ADR-009").is_empty());
        assert!(journal.lines_of("ADR-010").is_empty());
        assert_eq!(next_id(Some(text)), "ADR-003");
        // Le bloc fait partie de la section où il est, et ne la ferme pas.
        let first = journal.section("ADR-001").unwrap();
        assert!(first.contains("ADR-009: example"), "{first}");
        assert!(first.contains("ADR-010: tilde example"), "{first}");
        assert!(!first.contains("second"), "{first}");
    }

    #[test]
    fn a_fence_closes_only_with_the_same_character_and_enough_of_it() {
        // ```` ouvre; ``` ne ferme pas; ~~~ ne ferme pas; ```` ferme.
        let text = "````\n```\n## ADR-005: still code\n~~~\n````\n## ADR-006: real\n";
        let journal = Journal::parse(text);
        assert!(journal.lines_of("ADR-005").is_empty());
        assert_eq!(journal.lines_of("ADR-006"), [6]);
        // Une barrière non fermée couvre la fin du texte.
        let open = "## ADR-001: a\n```\n## ADR-002: b\n";
        assert!(Journal::parse(open).lines_of("ADR-002").is_empty());
        // Un bloc indenté de quatre espaces n'est pas une barrière.
        let indented = "    ```\n## ADR-003: c\n";
        assert_eq!(Journal::parse(indented).lines_of("ADR-003"), [2]);
        // Une barrière à accents graves dont la ligne d'info en contient un n'en est pas une.
        let inline = "```a`b\n## ADR-004: d\n";
        assert_eq!(Journal::parse(inline).lines_of("ADR-004"), [2]);
    }

    #[test]
    fn a_section_runs_to_the_next_level_two_heading() {
        let text =
            "## ADR-001: a\none `x`\n### sub\nstill `y`\n## Notes\nnot part\n## ADR-002: b\n";
        let journal = Journal::parse(text);
        let a = journal.section("ADR-001").unwrap();
        assert!(names(a, "x") && names(a, "y"), "{a}");
        assert!(!a.contains("not part"), "{a}");
        // Un nom n'est nommé qu'en entier et entre accents graves.
        assert!(!names("`export:a#fg`", "export:a#f"));
        assert!(!names("export:a#f", "export:a#f"));
    }

    #[test]
    fn a_section_is_appended_after_a_blank_line_in_the_project_format() {
        let rec = Record {
            title: "Waive 2 obligations",
            context: "two things",
            decision: "waived",
            consequences: "nothing proves them",
        };
        let first = with_section(None, "ADR-001", "2026-11-26", &rec);
        assert_eq!(
            first,
            "# Decisions\n\n## ADR-001: Waive 2 obligations\nStatus: accepted (2026-11-26)\nContext: two things\nDecision: waived\nConsequences: nothing proves them\n"
        );
        let second = with_section(Some(&first), "ADR-002", "2026-11-27", &rec);
        assert!(second.starts_with(&first));
        assert!(
            second.contains("\n\n## ADR-002: Waive 2 obligations\nStatus: accepted (2026-11-27)\n")
        );
        // Un texte sans retour à la ligne final, ou avec plusieurs, reçoit quand même une ligne
        // vide.
        let loose = with_section(Some("# Mine\n\nnotes"), "ADR-001", "2026-11-26", &rec);
        assert!(loose.starts_with("# Mine\n\nnotes\n\n## ADR-001:"));
        let many = with_section(Some("# Mine\n\n\n\n"), "ADR-001", "2026-11-26", &rec);
        assert!(many.starts_with("# Mine\n\n## ADR-001:"));
    }

    #[test]
    fn adr_numbers_are_compared_by_value_not_by_text() {
        let text = "## ADR-007: a\n`x`\n\n## ADR-0007: b\n`y`\n";
        let journal = Journal::parse(text);
        // Le même numéro, titré deux fois, quelle que soit l'écriture de celui qui le cite.
        for cited in ["ADR-007", "ADR-0007", "ADR-7"] {
            assert_eq!(journal.lines_of(cited), [1, 4], "{cited}");
            assert!(journal.section(cited).is_none(), "{cited}");
        }
        // Un seul titre: `ADR-7` et `ADR-007` le désignent tous deux.
        let one = Journal::parse("## ADR-007: a\n`x`\n");
        assert_eq!(one.lines_of("ADR-7"), [1]);
        assert!(one.section("ADR-0007").is_some());
        assert!(one.lines_of("ADR-8").is_empty());
        // Ce qui n'est pas un identifiant d'ADR ne désigne rien.
        for odd in ["", "ADR-", "ADR-x", "adr-7", "ADR-7a", " ADR-7"] {
            assert!(one.lines_of(odd).is_empty(), "{odd:?}");
        }
    }

    #[test]
    fn a_level_one_heading_closes_a_section_but_not_inside_a_code_block() {
        let text = "## ADR-001: a\n`x`\n# Other\n`y`\n";
        let a = Journal::parse(text).section("ADR-001").unwrap().to_string();
        assert!(names(&a, "x") && !names(&a, "y"), "{a}");
        let fenced = "## ADR-001: a\n`x`\n```\n# not a heading\n```\n`y`\n";
        let a = Journal::parse(fenced)
            .section("ADR-001")
            .unwrap()
            .to_string();
        assert!(names(&a, "x") && names(&a, "y"), "{a}");
    }

    #[test]
    fn verify_refuses_a_journal_the_reader_would_not_show_the_new_adr_in() {
        let rec = Record {
            title: "Waive 1 obligation",
            context: "c",
            decision: "d",
            consequences: "e",
        };
        let compose = |existing: Option<&str>| {
            let id = next_id(existing);
            let composed = with_section(existing, &id, "2026-11-26", &rec);
            (id, composed)
        };
        // Un bloc non fermé: l'ADR tomberait dedans.
        let open = "# D\n\n```md\n## ADR-001: example\n";
        let (id, composed) = compose(Some(open));
        let err = verify(Some(open), &composed, &id, &[])
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("not closed") && err.contains("nothing was written"),
            "{err}"
        );
        // Un journal sain: l'ADR est vu, une fois.
        let (id, composed) = compose(Some("# D\n"));
        verify(Some("# D\n"), &composed, &id, &[]).unwrap();
        // Une chose que la décision cite et que la section ne nomme pas: refusé.
        let err = verify(Some("# D\n"), &composed, &id, &["absent"])
            .unwrap_err()
            .to_string();
        assert!(err.contains("would not name"), "{err}");
        // Un journal absent: il commence par son titre, et l'ADR y est vu.
        let (id, composed) = compose(None);
        verify(None, &composed, &id, &[]).unwrap();
    }
}
