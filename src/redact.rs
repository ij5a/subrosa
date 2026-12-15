//! Mask the highest-value secret shapes before they land in the archive.
//! Conservative on purpose: these patterns almost never match prose, and only
//! the secret VALUE is replaced — surrounding words stay searchable. The source
//! transcripts are still cleartext; disk encryption is the real at-rest control.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::process::ExitCode;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use regex::{Captures, Regex};
use rusqlite::{OptionalExtension, TransactionBehavior};

static REDACTIONS: LazyLock<Vec<(&'static str, Regex)>> = LazyLock::new(|| {
    vec![
        (
            "private-key",
            Regex::new(
                r"(?s)-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----(.*?)-----END [A-Z0-9 ]*PRIVATE KEY-----",
            )
            .unwrap(),
        ),
        (
            "aws-key",
            Regex::new(r"(?:AKIA|ASIA)[0-9A-Z]{16}\b").unwrap(),
        ),
        (
            "bearer",
            Regex::new(r"(?i)\bbearer\s+([A-Za-z0-9._\-]{20,})").unwrap(),
        ),
        // A passphrase may contain spaces, so it has no end this side of the
        // newline, so take the whole rest of the line. Quotes inside it get masked
        // with everything else, which is the point: no pattern here tries to
        // find where a quoted value ends. One that did would close on the next
        // opening quote whenever the first is unterminated, and archive the
        // secret in between — and unterminated quotes are routine, because
        // ingest caps tool blocks mid-value before this runs.
        //
        // Neither side of the separator crosses a newline: "the passphrase:"
        // ending a sentence must not wipe the next line, and a "passphrase"
        // heading over a "=====" underline must not either.
        //
        // The boundaries are ASCII-only ((?-u:\b)) while \w stays Unicode.
        // Every turn carries ⚙/↪/…, and a Unicode \b puts the whole match on
        // the regex crate's slow path — measurably so at ingest. ASCII \b can
        // only match in more places here, never fewer, so nothing narrows.
        //
        // Runs before the generic rule, so it wins.
        (
            "passphrase",
            Regex::new(r"(?i)(?-u:\b)(\w*pass_?phrase)(?-u:\b)([^\S\n]*[=:][^\S\n]*)(.+)").unwrap(),
        ),
        // The leading \w* is load-bearing: `_` is a word character, so a bare
        // \b never matches inside MYSQL_PASSWORD= or api_token=. The whole key
        // name stays in group 1, so it's still readable.
        //
        // NOTE: one whitespace-delimited value, so `password="two words"`
        // masks only `two`. Widening this to understand quoting is what
        // opened the leak described above; a real fix needs a shell-aware
        // tokenizer, not a bigger regex.
        (
            "labeled-secret",
            Regex::new(
                r"(?i)(?-u:\b)(\w*(?:password|passwd|pwd|secret|token|api[_-]?key|mysql_pwd|access[_-]?key))(?-u:\b)(\s*[=:]\s*)(\S+)",
            )
            .unwrap(),
        ),
        // Requires a quote before the separator, so only JSON-style keys match.
        // Keeps the rule above from eating the next key name.
        (
            "quoted-key",
            Regex::new(
                r#"(?i)(?-u:\b)(\w*(?:password|passwd|pwd|secret|token|api[_-]?key|mysql_pwd|access[_-]?key))(?-u:\b)(\\*"\s*[=:]\s*)(\S+)"#,
            )
            .unwrap(),
        ),
        // Requires a quote before the separator, so a JSON passphrase key matches.
        (
            "quoted-passphrase",
            Regex::new(r#"(?i)(?-u:\b)(\w*pass_?phrase)(?-u:\b)(\\*"[^\S\n]*[=:][^\S\n]*)(.+)"#).unwrap(),
        ),
    ]
});

// The secret is the last capture group, or the whole match when a rule has none.
// The rest of the match, such as a key name or the BEGIN and END lines, stays.
fn mask_all<'t>(pat: &Regex, text: &'t str) -> Cow<'t, str> {
    pat.replace_all(text, |c: &Captures| {
        let (m, s) = (c.get(0).unwrap(), c.get(c.len() - 1).unwrap());
        let t = m.as_str();
        format!(
            "{}{}{}",
            &t[..s.start() - m.start()],
            mask(s.as_str()),
            &t[s.end() - m.start()..]
        )
    })
}

// Keep 3 chars at each end around ***, 2 for a 5-6 char secret, and *** alone
// for 4 or fewer. The middle never changes, so the mask hides the exact length.
fn mask(s: &str) -> String {
    // Quotes and a CR at either end are not part of the secret, so they stay outside the mask.
    let q = ['"', '\'', '\r'];
    let lead = s.len() - s.trim_start_matches(q).len();
    let v = s[lead..].trim_end_matches(q);
    let c: Vec<char> = v.chars().collect();

    // NOTE: an earlier mask (a 7-char ab***cd) or an old ‹redacted› marker stays, so a re-run changes nothing.
    // A real secret of that exact shape stays too. Tag masks with a unique marker if that ever matters.
    if c.is_empty()
        || (c.len() == 7 && c[2..5] == ['*'; 3])
        || matches!(
            v,
            "‹redacted›" | "‹redacted-aws-key›" | "‹redacted-private-key›"
        )
    {
        return s.to_owned();
    }
    let middle = if c.len() <= 4 {
        "***".to_owned()
    } else {
        let k = if c.len() <= 6 { 2 } else { 3 };
        let head: String = c[..k].iter().collect();
        let tail: String = c[c.len() - k..].iter().collect();
        format!("{head}***{tail}")
    };
    format!("{}{middle}{}", &s[..lead], &s[lead + v.len()..])
}

/// Borrows straight through when nothing matches — the overwhelmingly common
/// case — so clean turns cost zero copies here.
pub fn redact(text: &str) -> Cow<'_, str> {
    let mut acc = Cow::Borrowed(text);
    for (_, pat) in REDACTIONS.iter() {
        if pat.is_match(&acc) {
            acc = Cow::Owned(mask_all(pat, &acc).into_owned());
        }
    }
    acc
}

/// `subrosa redact`: reapply today's rules to stored turns. Prints counts
/// only, never turn text or a matched value.
pub fn run(apply: bool) -> ExitCode {
    match rewrite(apply) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("[subrosa] redact: {e}");
            ExitCode::FAILURE
        }
    }
}

fn rewrite(apply: bool) -> rusqlite::Result<ExitCode> {
    let mut conn = crate::db::connect()?;
    let mut per_rule = vec![0usize; REDACTIONS.len()];
    let mut per_session: BTreeMap<String, usize> = BTreeMap::new();
    let mut changes: Vec<(i64, String, String)> = Vec::new();
    {
        let mut stmt = conn
            .prepare("SELECT id, session_id, text FROM turns WHERE text IS NOT NULL ORDER BY id")?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            let (id, sid, text): (i64, String, String) = (r.get(0)?, r.get(1)?, r.get(2)?);
            let mut cur: Option<String> = None;
            for (i, (_, pat)) in REDACTIONS.iter().enumerate() {
                let src = cur.as_deref().unwrap_or(&text);
                let next = mask_all(pat, src);
                if next != src {
                    per_rule[i] += 1;
                    cur = Some(next.into_owned());
                }
            }
            if let Some(new) = cur {
                *per_session.entry(sid.clone()).or_default() += 1;
                changes.push((id, sid, new));
            }
        }
    }

    println!(
        "{} turn(s) hold text that today's rules mask",
        changes.len()
    );
    for ((name, _), n) in REDACTIONS.iter().zip(&per_rule) {
        println!("  {name}: {n}");
    }
    for (sid, n) in &per_session {
        println!("  session {sid}: {n}");
    }
    if !apply {
        if !changes.is_empty() {
            println!("rewrite them with: subrosa redact --apply");
        }
        return Ok(ExitCode::SUCCESS);
    }

    // Take the write lock first, so no index can appear after the checks below.
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let has_table = |name: &str| -> rusqlite::Result<bool> {
        Ok(tx
            .query_row(
                "SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1",
                [name],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    };
    let (tri, vectors) = (has_table("turns_fts_tri")?, has_table("turn_embeddings")?);

    // Without this, FTS5 keeps the old tokens in the index until a later merge.
    tx.execute(
        "INSERT INTO turns_fts(turns_fts, rank) VALUES('secure-delete', 1)",
        [],
    )?;
    if tri {
        tx.execute(
            "INSERT INTO turns_fts_tri(turns_fts_tri, rank) VALUES('secure-delete', 1)",
            [],
        )?;
    }
    for (id, _, new) in &changes {
        tx.execute(
            "UPDATE turns SET text=?2 WHERE id=?1",
            rusqlite::params![id, new],
        )?;
        if vectors {
            tx.execute("DELETE FROM turn_embeddings WHERE turn_id=?1", [id])?;
        }
    }
    tx.commit()?;

    for sid in per_session.keys() {
        if let Err(e) = crate::tags::derive_tags(&conn, sid) {
            eprintln!("[subrosa] tag derivation {sid}: {e}");
        }
    }

    // NOTE: VACUUM builds its copy in RAM (temp_store=MEMORY in db::tune). Set temp_store=FILE first if an archive outgrows RAM.
    conn.execute_batch("VACUUM")?;

    // The old text stays in the WAL file until a full reset truncates it. A
    // checkpoint by another connection returns busy at once, so retry for 30 s.
    let deadline = Instant::now() + Duration::from_secs(30);
    let blocked = loop {
        let busy: i64 = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get(0))?;
        if busy == 0 || Instant::now() >= deadline {
            break busy;
        }
        std::thread::sleep(Duration::from_millis(200));
    };
    if blocked != 0 {
        eprintln!(
            "[subrosa] redact: another connection blocked the WAL reset, so the old text may remain there. Run the command again."
        );
        return Ok(ExitCode::FAILURE);
    }

    println!(
        "rewrote {} turn(s) in {} session(s)",
        changes.len(),
        per_session.len()
    );
    println!("snapshots and the mirror copy made before this run still hold the old text");
    println!("replace them with: subrosa backup --force --keep 1");
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::redact;

    #[test]
    fn masks_common_secret_shapes() {
        assert_eq!(redact("key AKIAIOSFODNN7EXAMPLE ok"), "key AKI***PLE ok");
        assert_eq!(redact("password=hunter2 rest"), "password=hun***er2 rest");
        assert_eq!(
            redact("Authorization: Bearer abcdefghijklmnopqrstu.vwxyz"),
            "Authorization: Bearer abc***xyz"
        );
        let pem = "-----BEGIN RSA PRIVATE KEY-----\nzzz\n-----END RSA PRIVATE KEY-----";
        assert_eq!(redact(pem), pem.replace("\nzzz\n", "\nz***z\n"));
    }

    /// A key glued to a word character on its left is still a key. The right
    /// side keeps its boundary, so plain words and longer runs stay.
    #[test]
    fn masks_an_aws_key_with_no_boundary_before_it() {
        assert_eq!(redact("id AAKIAIOSFODNN7EXAMPLE ok"), "id AAKI***PLE ok");
        assert_eq!(redact("csv\\nAKIAIOSFODNN7EXAMPLE"), "csv\\nAKI***PLE");
        for s in ["MALAYSIA EURASIA ASIAPACIFIC", "AKIAIOSFODNN7EXAMPLEX"] {
            assert_eq!(redact(s), s);
        }
    }

    /// subrosa's own mirror passphrase, in every shape a session can show it.
    /// Two things make these match: `_` is a word character, so the pattern
    /// has to allow a prefix before the keyword; and a passphrase may contain
    /// spaces, so a value pattern that stops at the first one leaks the rest.
    /// Quoted shapes are masked to the end of the line. A quote at either end stays
    /// outside the mask, and nothing here tries to work out where a quoted value ends.
    #[test]
    fn masks_its_own_passphrase() {
        let secret = "correct horse battery staple";
        for line in [
            "SUBROSA_MIRROR_PASSPHRASE=\"correct horse battery staple\" subrosa backup --force",
            "SUBROSA_MIRROR_PASSPHRASE=correct horse battery staple subrosa backup --force",
            "mirror_passphrase=correct horse battery staple",
            "export SUBROSA_MIRROR_PASSPHRASE='correct horse battery staple'",
            "passphrase: correct horse battery staple",
            r#"SUBROSA_MIRROR_PASSPHRASE="correct \"horse battery staple\"" subrosa backup"#,
            r#"export SUBROSA_MIRROR_PASSPHRASE='correct \'horse battery staple\''"#,
            r#"{"SUBROSA_MIRROR_PASSPHRASE": "correct horse battery staple"}"#,
            r#"{\"mirror_passphrase\": \"correct horse battery staple\"}"#,
        ] {
            let got = redact(line);
            for word in secret.split(' ') {
                assert!(!got.contains(word), "leaked {word:?} from {line:?}: {got}");
            }
            let (_, rest) = got.rsplit_once("***").expect("the value should be masked");
            assert!(
                rest.trim_end_matches(['"', '\'']).chars().count() <= 3,
                "the value should be masked to end of line: {got}"
            );
        }
        assert!(!redact("export MYSQL_PASSWORD=hunter2").contains("hunter2"));
    }

    /// An unterminated quote used to close on the NEXT value's opening quote,
    /// leaving that secret in the clear. No quoted branch exists now, so the
    /// second key matches the generic rule on its own.
    #[test]
    fn an_unterminated_quote_cannot_expose_a_later_value_on_the_same_line() {
        let got = redact(r#"API_KEY="abc PASSWORD="s3cr3t-live" x"#);
        assert!(!got.contains("s3cr3t-live"), "leaked: {got}");
        assert!(got.contains("PASSWORD"), "ate the next key name: {got}");
    }

    /// A sentence ending in "the passphrase:" must not wipe the line after it,
    /// and neither must a "passphrase" heading over a "=====" underline —
    /// so nothing on either side of the separator crosses a newline.
    #[test]
    fn the_passphrase_separator_does_not_cross_a_newline() {
        for s in [
            "set the mirror passphrase:\nsubrosa backup --force",
            "passphrase\n=====\nbody text here",
        ] {
            assert_eq!(redact(s), s, "masked across a newline: {s:?}");
        }
    }

    /// A turn is every block joined with "\n", and ingest caps tool blocks
    /// before this runs — so an unterminated quote is something subrosa
    /// manufactures. A quoted value that could cross the newline would run on
    /// to the next line's opening quote and archive the secret in between.
    #[test]
    fn an_unterminated_quote_cannot_swallow_the_next_line() {
        let turn = "⚙ Bash API_KEY=\"abcdefgh…\n↪ ok\nPASSWORD=\"s3cr3t-live-value\" done";
        let got = redact(turn);
        assert!(!got.contains("s3cr3t-live-value"), "leaked: {got}");
        assert!(got.contains("PASSWORD"), "ate the next key name: {got}");
        assert!(got.contains("↪ ok"), "swallowed a line: {got}");
        assert_eq!(got.lines().count(), 3, "lines went missing: {got}");
    }

    /// Only passphrase keys eat the rest of the line. A generic key takes one
    /// whitespace-delimited value and leaves the sentence after it searchable —
    /// which is also why a quoted value with a space in it only masks its
    /// first word. That limitation is the price of never running past the
    /// value; see the note on the pattern.
    #[test]
    fn generic_keys_take_one_value_and_leave_the_sentence() {
        assert_eq!(
            redact("token: abc123 and then we deployed the service"),
            "token: ab***23 and then we deployed the service"
        );
        assert_eq!(
            redact("password=\"hunter 2\" rest"),
            "password=\"hu***er 2\" rest"
        );
    }

    #[test]
    fn leaves_prose_alone() {
        let s = "the token bucket algorithm rate-limits requests";
        assert_eq!(redact(s), s); // "token" without =/: value attached stays
    }

    /// The 3 length bands, chars not bytes, quotes and a CR kept outside the mask, and a
    /// second pass that changes nothing. Only an exact old ‹redacted› marker is left as is.
    #[test]
    fn masks_keep_the_ends_and_a_second_pass_changes_nothing() {
        for (value, want) in [
            ("abcd", "***"),
            ("foobar", "fo***ar"),
            ("1234567890", "123***890"),
            ("pässwörd1", "päs***rd1"),
            ("\"abcd\"", "\"***\""),
        ] {
            let input = format!("token={value}");
            let got = redact(&input);
            assert_eq!(got, format!("token={want}"));
            assert_eq!(redact(&got), got, "a second pass changed {got}");
        }
        assert_eq!(
            redact("password=‹redacted› rest"),
            "password=‹redacted› rest"
        );
        assert_eq!(redact("passphrase: abcd\r"), "passphrase: ***\r");
        assert_eq!(
            redact("passphrase: ‹redacted› hunter2"),
            "passphrase: ‹re***er2"
        );
    }

    /// JSON puts a quote between the key and the separator, plain or escaped inside
    /// a tool call. JSON punctuation after the value stays inside the mask.
    #[test]
    fn masks_a_value_after_a_quoted_key() {
        for (line, want) in [
            (
                r#"{"password": "hunter2", "api_key": "sk-live-0123456789"}"#,
                r#"{"password": "hun***2", "api_key": "sk-***9"}"#,
            ),
            (
                r#"⚙ Bash {"command": "curl -d '{\"password\": \"hunter2\"}' https://x"}"#,
                r#"⚙ Bash {"command": "curl -d '{\"password\": \"h***\"}' https://x"}"#,
            ),
            (r#""password" = "hunter2""#, r#""password" = "hun***er2""#),
        ] {
            let got = redact(line);
            assert_eq!(got, want);
            assert_eq!(redact(&got), got, "a second pass changed {got}");
        }
        let nested = r#"⚙ Bash {"command": "curl -d \"{\\\"password\\\": \\\"NestedEsc99secret\\\"}\" https://x"}"#;
        let got = redact(nested);
        assert!(!got.contains("NestedEsc99secret"), "{got}");
        assert_eq!(redact(&got), got);
        let glued = r#"⚙ Write {"content": "headers = {\"api_key\": API_KEY}\npassword = \"hunter2secret\"\n"}"#;
        assert!(!redact(glued).contains("hunter2secret"));
        let after_phrase = "{\"passphrase\": \"x\"} password:\nhunter2secret";
        assert!(!redact(after_phrase).contains("hunter2secret"));
    }
}
