//! `lb setup-agents`: install the loadbearer skill and a short instructions
//! block for every AI agent found on this machine, idempotently.

use crate::cli::{Ctx, Fail, SetupArgs, exit, print_json};
use crate::config::home_dir;
use serde::Serialize;
use std::path::{Path, PathBuf};

pub const SKILL_MD: &str = include_str!("../agent/skills/loadbearer/SKILL.md");
pub const BLOCK_BODY: &str = include_str!("../agent/instructions-block.md");
pub const START: &str = "<!-- loadbearer:start -->";
pub const END: &str = "<!-- loadbearer:end -->";

/// One agent. To support another agent, add one entry to [`TARGETS`].
pub struct AgentTarget {
    pub name: &'static str,
    /// The agent's config directory, relative to $HOME. `*` matches any one
    /// directory name. An agent whose directory is missing is skipped.
    pub root: &'static str,
    /// Where the skill goes, relative to the root.
    pub skill_dir: &'static str,
    /// Global instructions file, relative to the root.
    pub instructions: &'static str,
}

pub const TARGETS: &[AgentTarget] = &[
    AgentTarget {
        name: "claude",
        root: ".claude",
        skill_dir: "skills/loadbearer",
        instructions: "CLAUDE.md",
    },
    AgentTarget {
        name: "codex",
        root: ".codex",
        skill_dir: "skills/loadbearer",
        instructions: "AGENTS.md",
    },
    AgentTarget {
        // Gemini (e.g. Neon) via Antigravity under T3, which runs it with its
        // own per-provider config dir. Tested: skills are read from
        // <root>/skills and rules from <root>/AGENTS.md there; ~/.gemini/config
        // and ~/.gemini/antigravity/skills are not read.
        name: "antigravity",
        root: ".t3/userdata/providers/antigravity/*/config",
        skill_dir: "skills/loadbearer",
        instructions: "AGENTS.md",
    },
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Change {
    Create,
    Update,
    Unchanged,
}

#[derive(Debug, Serialize)]
pub struct Action {
    pub target: &'static str,
    pub kind: &'static str,
    pub path: PathBuf,
    pub change: Change,
    #[serde(skip)]
    pub content: String,
}

/// The existing directories a root pattern matches under `home`.
pub fn expand_root(home: &Path, root: &str) -> Vec<PathBuf> {
    let mut paths = vec![home.to_path_buf()];
    for comp in root.split('/') {
        let mut next = Vec::new();
        for p in paths {
            if comp == "*" {
                if let Ok(rd) = std::fs::read_dir(&p) {
                    let mut dirs: Vec<PathBuf> = rd
                        .filter_map(|e| e.ok())
                        .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
                        .map(|e| e.path())
                        .collect();
                    dirs.sort();
                    next.extend(dirs);
                }
            } else {
                next.push(p.join(comp));
            }
        }
        paths = next;
    }
    paths.retain(|p| p.is_dir());
    paths
}

/// Insert or replace the marked loadbearer block, leaving everything else alone.
pub fn upsert_block(existing: &str, body: &str) -> String {
    let block = format!("{START}\n{}\n{END}", body.trim_end());
    if let (Some(s), Some(e)) = (existing.find(START), existing.find(END))
        && s < e
    {
        let mut out = String::with_capacity(existing.len());
        out.push_str(&existing[..s]);
        out.push_str(&block);
        out.push_str(&existing[e + END.len()..]);
        return out;
    }
    let mut out = existing.trim_end().to_string();
    if !out.is_empty() {
        out.push_str("\n\n");
    }
    out.push_str(&block);
    out.push('\n');
    out
}

fn change_for(path: &Path, content: &str) -> Change {
    match std::fs::read_to_string(path) {
        Ok(old) if old == content => Change::Unchanged,
        Ok(_) => Change::Update,
        Err(_) => Change::Create,
    }
}

/// Everything setup-agents would write, for the selected targets.
pub fn plan(home: &Path, only: &[String]) -> Vec<Action> {
    let mut actions = Vec::new();
    for t in TARGETS {
        if !only.is_empty() && !only.iter().any(|o| o == t.name) {
            continue;
        }
        for dir in expand_root(home, t.root) {
            let skill = dir.join(t.skill_dir).join("SKILL.md");
            actions.push(Action {
                target: t.name,
                kind: "skill",
                change: change_for(&skill, SKILL_MD),
                path: skill,
                content: SKILL_MD.to_string(),
            });
            let instr = dir.join(t.instructions);
            let old = std::fs::read_to_string(&instr).unwrap_or_default();
            let new = upsert_block(&old, BLOCK_BODY);
            actions.push(Action {
                target: t.name,
                kind: "instructions",
                change: change_for(&instr, &new),
                path: instr,
                content: new,
            });
        }
    }
    actions
}

pub fn apply(actions: &[Action]) -> std::io::Result<()> {
    for a in actions {
        if a.change == Change::Unchanged {
            continue;
        }
        if let Some(parent) = a.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let tmp = a.path.with_extension("lb-tmp");
        std::fs::write(&tmp, &a.content)?;
        std::fs::rename(&tmp, &a.path)?;
    }
    Ok(())
}

/// Targets with something missing or outdated (for `lb doctor`).
pub fn missing_installs() -> Vec<String> {
    let mut out: Vec<String> = plan(&home_dir(), &[])
        .into_iter()
        .filter(|a| a.change != Change::Unchanged)
        .map(|a| format!("{} {}", a.target, a.kind))
        .collect();
    out.dedup();
    out
}

fn tilde(p: &Path) -> String {
    match p.strip_prefix(home_dir()) {
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => p.display().to_string(),
    }
}

pub fn run(ctx: &Ctx, a: SetupArgs) -> Result<i32, Fail> {
    if a.list {
        let list: Vec<serde_json::Value> = TARGETS
            .iter()
            .map(|t| {
                serde_json::json!({
                    "name": t.name,
                    "roots": [format!("~/{}", t.root)],
                    "skill": format!("<root>/{}/SKILL.md", t.skill_dir),
                    "instructions": format!("<root>/{}", t.instructions),
                })
            })
            .collect();
        if ctx.json {
            print_json(&list);
        } else {
            for t in TARGETS {
                println!(
                    "{:<12} roots: ~/{}  skill: <root>/{}/SKILL.md  instructions: <root>/{}",
                    t.name, t.root, t.skill_dir, t.instructions
                );
            }
        }
        return Ok(exit::OK);
    }
    for name in &a.target {
        if !TARGETS.iter().any(|t| t.name == name) {
            let known: Vec<&str> = TARGETS.iter().map(|t| t.name).collect();
            return Err(Fail::new(
                exit::USAGE,
                format!("unknown target {name:?}; known: {}", known.join(", ")),
            ));
        }
    }
    let actions = plan(&home_dir(), &a.target);
    if !a.dry_run {
        apply(&actions).map_err(|e| Fail::new(exit::FAILED, format!("cannot write: {e}")))?;
    }
    let on_path = crate::doctor::on_minimal_path("lb").is_some();
    if ctx.json {
        print_json(&serde_json::json!({
            "dry_run": a.dry_run,
            "actions": actions,
            "lb_on_minimal_path": on_path,
        }));
    } else {
        for x in &actions {
            let verb = match (x.change, a.dry_run) {
                (Change::Unchanged, _) => "unchanged",
                (Change::Create, false) => "created",
                (Change::Update, false) => "updated",
                (Change::Create, true) => "would create",
                (Change::Update, true) => "would update",
            };
            println!("{:<12} {:<13} {}  {verb}", x.target, x.kind, tilde(&x.path));
        }
        if actions.is_empty() {
            println!("no agent config directories found");
        }
        if !on_path {
            println!(
                "warning: `lb` is not on the minimal PATH agents' non-login shells use.\n  fix: sudo ln -sf {} /usr/local/bin/lb",
                std::env::current_exe()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|_| "~/.local/bin/lb".into())
            );
        }
    }
    Ok(exit::OK)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn block_is_appended_once_and_replaced() {
        let orig = "# Other section\n\nKeep me.\n";
        let once = upsert_block(orig, "hello");
        assert!(once.starts_with(orig.trim_end()));
        assert!(once.contains(&format!("{START}\nhello\n{END}")));
        assert_eq!(upsert_block(&once, "hello"), once, "idempotent");
        let changed = upsert_block(&once, "bye");
        assert!(changed.contains("bye") && !changed.contains("hello"));
        assert_eq!(changed.matches(START).count(), 1);
        assert!(changed.starts_with("# Other section"));
        let tail = format!("{once}\n# After\n");
        let re = upsert_block(&tail, "bye");
        assert!(re.ends_with("# After\n"), "text after the block is kept");
        assert_eq!(upsert_block("", "x"), format!("{START}\nx\n{END}\n"));
    }

    #[test]
    fn plan_and_apply_in_fake_home() {
        let home = tempfile::tempdir().unwrap();
        let h = home.path();
        std::fs::create_dir_all(h.join(".claude")).unwrap();
        std::fs::write(h.join(".claude/CLAUDE.md"), "# Mine\n\nstuff\n").unwrap();
        std::fs::create_dir_all(h.join(".t3/userdata/providers/antigravity/abc123/config"))
            .unwrap();
        std::fs::write(
            h.join(".t3/userdata/providers/antigravity/abc123/config/config.json"),
            "{}",
        )
        .unwrap();
        let acts = plan(h, &[]);
        let paths: Vec<String> = acts.iter().map(|a| tilde_rel(h, &a.path)).collect();
        assert!(paths.contains(&".claude/skills/loadbearer/SKILL.md".to_string()));
        assert!(paths.contains(&".claude/CLAUDE.md".to_string()));
        assert!(
            !paths.iter().any(|p| p.starts_with(".codex")),
            "no ~/.codex: skipped"
        );
        assert!(!paths.iter().any(|p| p.starts_with(".gemini")));
        assert!(
            paths.contains(
                &".t3/userdata/providers/antigravity/abc123/config/AGENTS.md".to_string()
            )
        );
        assert!(
            paths.contains(
                &".t3/userdata/providers/antigravity/abc123/config/skills/loadbearer/SKILL.md"
                    .to_string()
            )
        );
        apply(&acts).unwrap();
        let claude = std::fs::read_to_string(h.join(".claude/CLAUDE.md")).unwrap();
        assert!(claude.starts_with("# Mine\n\nstuff\n"));
        assert!(claude.contains(START));
        assert_eq!(
            std::fs::read_to_string(
                h.join(".t3/userdata/providers/antigravity/abc123/config/config.json")
            )
            .unwrap(),
            "{}",
            "other files untouched"
        );
        assert!(plan(h, &[]).iter().all(|a| a.change == Change::Unchanged));
        let only = plan(h, &["codex".to_string()]);
        assert!(only.is_empty());
    }

    fn tilde_rel(home: &Path, p: &Path) -> String {
        p.strip_prefix(home).unwrap().display().to_string()
    }

    #[test]
    fn skill_has_frontmatter_and_triggers() {
        assert!(SKILL_MD.starts_with("---\nname: loadbearer\ndescription: "));
        let desc = SKILL_MD.lines().nth(2).unwrap().to_lowercase();
        for word in [
            "ci",
            "tests",
            "builds",
            "benchmarks",
            "simulations",
            "offload",
            "spread load",
            "use my other machines",
            "parallel",
            "long",
        ] {
            assert!(desc.contains(word), "description lacks {word:?}");
        }
        assert!(SKILL_MD.contains("lb guide"));
        let lines = BLOCK_BODY.lines().count();
        assert!(
            (5..=8).contains(&lines),
            "instructions block is {lines} lines"
        );
    }
}
