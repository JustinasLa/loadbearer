//! The agent docs must match the real CLI.

use clap::Parser;
use loadbearer::cli::{Cli, GUIDE, subcommand_names};

/// Minimal shell word splitting: handles '...' and "..." and backslash escapes.
fn shell_split(s: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut cur = String::new();
    let mut in_word = false;
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        match c {
            '\'' => {
                in_word = true;
                for d in chars.by_ref() {
                    if d == '\'' {
                        break;
                    }
                    cur.push(d);
                }
            }
            '"' => {
                in_word = true;
                while let Some(d) = chars.next() {
                    match d {
                        '"' => break,
                        '\\' => {
                            if let Some(e) = chars.next() {
                                cur.push(e);
                            }
                        }
                        _ => cur.push(d),
                    }
                }
            }
            '\\' => {
                in_word = true;
                if let Some(e) = chars.next() {
                    cur.push(e);
                }
            }
            c if c.is_whitespace() => {
                if in_word {
                    words.push(std::mem::take(&mut cur));
                    in_word = false;
                }
            }
            c => {
                in_word = true;
                cur.push(c);
            }
        }
    }
    if in_word {
        words.push(cur);
    }
    words
}

/// `lb ...` command lines from the guide's code blocks and inline code spans.
fn guide_examples() -> Vec<String> {
    let mut out = Vec::new();
    let mut in_block = false;
    for line in GUIDE.lines() {
        if line.starts_with("```") {
            in_block = !in_block;
            continue;
        }
        if in_block {
            let l = line.trim();
            if l.starts_with("lb ") {
                // strip a trailing "  # comment"
                let cmd = match l.find("  #") {
                    Some(i) => &l[..i],
                    None => l,
                };
                out.push(cmd.trim().to_string());
            }
        }
    }
    let prose: String = GUIDE.split("```").step_by(2).collect::<Vec<_>>().join("\n");
    for part in prose.split('`').skip(1).step_by(2) {
        // skip bare mentions (`lb run`) and placeholders (`lb drain HOST`)
        if part.starts_with("lb ")
            && part.split_whitespace().count() > 2
            && !part.chars().any(|c| c.is_ascii_uppercase())
        {
            out.push(part.to_string());
        }
    }
    out
}

#[test]
fn every_subcommand_is_in_the_guide() {
    for name in subcommand_names() {
        assert!(
            GUIDE.contains(&format!("lb {name}")),
            "docs/AGENT_GUIDE.md does not mention `lb {name}`"
        );
    }
}

#[test]
fn guide_examples_parse() {
    let examples = guide_examples();
    assert!(examples.len() >= 10, "found only {examples:?}");
    for ex in examples {
        let words = shell_split(&ex);
        if let Err(e) = Cli::try_parse_from(&words) {
            panic!("guide example `{ex}` does not parse: {e}");
        }
    }
}

#[test]
fn guide_is_compact() {
    let n = GUIDE.lines().count();
    assert!(n <= 80, "guide is {n} lines; keep it at most ~80");
}

#[test]
fn skill_examples_parse() {
    for part in loadbearer::agents::SKILL_MD.split('`').skip(1).step_by(2) {
        if part.starts_with("lb ") && !part.chars().any(|c| c.is_ascii_uppercase()) {
            let words = shell_split(part);
            Cli::try_parse_from(&words).unwrap_or_else(|e| panic!("skill example `{part}`: {e}"));
        }
    }
}

#[test]
fn repo_skill_copy_matches_source() {
    let repo = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let copy = std::fs::read_to_string(repo.join(".agents/skills/loadbearer/SKILL.md")).unwrap();
    assert_eq!(copy, loadbearer::agents::SKILL_MD);
}

#[test]
fn split_handles_quotes() {
    assert_eq!(
        shell_split(r#"lb run -- 'echo $X; y' "a b" c\ d"#),
        vec!["lb", "run", "--", "echo $X; y", "a b", "c d"]
    );
}
