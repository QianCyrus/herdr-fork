//! First-launch import of an upstream Herdr session into herdr-fork.
//!
//! herdr-fork keeps its own directories, so upstream Herdr, stable or preview,
//! is never touched. On the first launch of the default session, when the fork
//! has no session yet and upstream has one, the user is asked whether to fork
//! it. A yes copies the upstream layout, so the same workspaces, tabs, and
//! terminal directories appear in the sidebar, and copies `config.toml` when
//! the fork has none. Upstream files are only read.
//!
//! Agent conversation references are dropped from the copy. Resuming them here
//! would run a second agent on a conversation the upstream session may still
//! be using, so forked terminals start as shells in the same directories.

use std::io::{self, BufRead, IsTerminal, Write};
use std::path::Path;

use serde_json::{json, Value};

const SESSION_FILE: &str = "session.json";
const CONFIG_FILE: &str = "config.toml";
/// Records the user's answer so the question is asked once.
const DECISION_FILE: &str = "upstream-import.json";
/// Pane fields that would start or resume an agent in the copy.
const AGENT_PANE_FIELDS: [&str; 5] = [
    "agent_session",
    "agent_resume",
    "launch_argv",
    "managed_agent_kind",
    "agent_name",
];

#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    /// Nothing to offer, the fork already has a session, or the user already answered.
    Skipped,
    Imported,
    Declined,
}

struct Summary {
    workspaces: usize,
    tabs: usize,
}

/// Offers the import before the fork's server first starts for the default session.
pub fn offer_on_first_launch() {
    if crate::session::active_name().is_some() {
        return;
    }
    let source = crate::config::upstream_config_dir();
    let target = crate::config::config_dir();
    let interactive = io::stdin().is_terminal();
    let result = offer(
        &source,
        &target,
        interactive,
        &mut io::stdin().lock(),
        &mut io::stderr(),
    );
    if let Err(error) = result {
        tracing::warn!(%error, "upstream session import failed");
        eprintln!("herdr: could not fork the previous Herdr session ({error}); starting empty");
    }
}

fn offer(
    source: &Path,
    target: &Path,
    interactive: bool,
    input: &mut impl BufRead,
    output: &mut impl Write,
) -> io::Result<Outcome> {
    if target.join(SESSION_FILE).exists() || target.join(DECISION_FILE).exists() {
        return Ok(Outcome::Skipped);
    }
    let Some((session, summary)) = read_upstream_session(&source.join(SESSION_FILE)) else {
        return Ok(Outcome::Skipped);
    };
    // Without a terminal there is no one to ask; ask on the next interactive launch.
    if !interactive {
        return Ok(Outcome::Skipped);
    }
    write!(
        output,
        "Found your previous Herdr session in {} ({} workspaces, {} tabs).\n\
         Fork it into herdr-fork? Your original Herdr stays unchanged. [Y/n] ",
        source.display(),
        summary.workspaces,
        summary.tabs
    )?;
    output.flush()?;
    let mut answer = String::new();
    input.read_line(&mut answer)?;
    let accepted = matches!(
        answer.trim().to_ascii_lowercase().as_str(),
        "" | "y" | "yes"
    );

    std::fs::create_dir_all(target)?;
    if !accepted {
        record_decision(target, "declined", source)?;
        writeln!(
            output,
            "Starting with an empty session. Delete {} to be asked again.",
            target.join(DECISION_FILE).display()
        )?;
        return Ok(Outcome::Declined);
    }

    write_atomically(
        &target.join(SESSION_FILE),
        &serde_json::to_vec_pretty(&without_agents(session)).map_err(io::Error::other)?,
    )?;
    let source_config = source.join(CONFIG_FILE);
    let target_config = target.join(CONFIG_FILE);
    if source_config.is_file() && !target_config.exists() {
        std::fs::copy(&source_config, &target_config)?;
    }
    record_decision(target, "imported", source)?;
    writeln!(
        output,
        "Forked {} workspaces and {} tabs. Agents start fresh; your original sessions are untouched.",
        summary.workspaces, summary.tabs
    )?;
    Ok(Outcome::Imported)
}

/// The upstream session and its size, or `None` when it is missing or unreadable.
fn read_upstream_session(path: &Path) -> Option<(Value, Summary)> {
    let session: Value = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
    let workspaces = session["workspaces"].as_array()?;
    if workspaces.is_empty() {
        return None;
    }
    let summary = Summary {
        workspaces: workspaces.len(),
        tabs: workspaces
            .iter()
            .map(|workspace| workspace["tabs"].as_array().map_or(0, Vec::len))
            .sum(),
    };
    Some((session, summary))
}

/// Removes every pane field that would start or resume an agent.
fn without_agents(mut session: Value) -> Value {
    for workspace in session["workspaces"].as_array_mut().into_iter().flatten() {
        for tab in workspace["tabs"].as_array_mut().into_iter().flatten() {
            for pane in tab["panes"]
                .as_object_mut()
                .into_iter()
                .flat_map(|panes| panes.values_mut())
            {
                if let Some(pane) = pane.as_object_mut() {
                    for field in AGENT_PANE_FIELDS {
                        pane.remove(field);
                    }
                }
            }
        }
    }
    session
}

fn record_decision(target: &Path, decision: &str, source: &Path) -> io::Result<()> {
    let record = json!({
        "decision": decision,
        "source": source.display().to_string(),
    });
    write_atomically(
        &target.join(DECISION_FILE),
        &serde_json::to_vec_pretty(&record).map_err(io::Error::other)?,
    )
}

fn write_atomically(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let temporary = path.with_extension("json.tmp");
    std::fs::write(&temporary, bytes)?;
    std::fs::rename(&temporary, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Dirs {
        root: std::path::PathBuf,
    }

    impl Dirs {
        fn new(name: &str) -> Self {
            let root = std::env::temp_dir()
                .join(format!("herdr-fork-import-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(root.join("upstream")).unwrap();
            Self { root }
        }
        fn source(&self) -> std::path::PathBuf {
            self.root.join("upstream")
        }
        fn target(&self) -> std::path::PathBuf {
            self.root.join("fork")
        }
    }

    impl Drop for Dirs {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn upstream_session() -> Value {
        json!({
            "version": 3,
            "workspaces": [{
                "id": "w1",
                "custom_name": "api",
                "tabs": [
                    {"panes": {"1": {
                        "cwd": "/src/api",
                        "label": "server",
                        "agent_name": "reviewer",
                        "managed_agent_kind": "claude",
                        "agent_session": {"source": "hook", "agent": "claude", "kind": "id", "value": "abc"},
                        "agent_resume": {"source": "hook", "agent": "claude", "argv": ["claude", "--resume", "abc"]},
                        "launch_argv": ["claude"],
                    }}},
                    {"panes": {"2": {"cwd": "/src/api"}}},
                ],
            }],
        })
    }

    fn run(dirs: &Dirs, interactive: bool, answer: &str) -> (Outcome, String) {
        let mut output = Vec::new();
        let outcome = offer(
            &dirs.source(),
            &dirs.target(),
            interactive,
            &mut answer.as_bytes(),
            &mut output,
        )
        .unwrap();
        (outcome, String::from_utf8(output).unwrap())
    }

    fn write_upstream(dirs: &Dirs) -> Vec<u8> {
        let bytes = serde_json::to_vec(&upstream_session()).unwrap();
        std::fs::write(dirs.source().join(SESSION_FILE), &bytes).unwrap();
        std::fs::write(dirs.source().join(CONFIG_FILE), "[ui]\n").unwrap();
        bytes
    }

    #[test]
    fn yes_copies_the_layout_without_agents_and_leaves_upstream_untouched() {
        let dirs = Dirs::new("yes");
        let original = write_upstream(&dirs);

        let (outcome, prompt) = run(&dirs, true, "\n");

        assert_eq!(outcome, Outcome::Imported);
        assert!(prompt.contains("1 workspaces, 2 tabs"));
        let forked: Value =
            serde_json::from_slice(&std::fs::read(dirs.target().join(SESSION_FILE)).unwrap())
                .unwrap();
        let pane = &forked["workspaces"][0]["tabs"][0]["panes"]["1"];
        assert_eq!(pane["cwd"], "/src/api");
        assert_eq!(pane["label"], "server");
        for field in AGENT_PANE_FIELDS {
            assert!(pane.get(field).is_none(), "{field} was copied");
        }
        assert_eq!(forked["workspaces"][0]["custom_name"], "api");
        assert_eq!(
            std::fs::read_to_string(dirs.target().join(CONFIG_FILE)).unwrap(),
            "[ui]\n"
        );
        assert_eq!(
            std::fs::read(dirs.source().join(SESSION_FILE)).unwrap(),
            original
        );
        // The question is asked once.
        assert_eq!(run(&dirs, true, "y\n").0, Outcome::Skipped);
    }

    #[test]
    fn no_starts_empty_and_is_remembered() {
        let dirs = Dirs::new("no");
        write_upstream(&dirs);

        assert_eq!(run(&dirs, true, "n\n").0, Outcome::Declined);

        assert!(!dirs.target().join(SESSION_FILE).exists());
        assert!(!dirs.target().join(CONFIG_FILE).exists());
        assert_eq!(run(&dirs, true, "y\n").0, Outcome::Skipped);
    }

    #[test]
    fn nothing_is_asked_without_a_terminal_an_upstream_session_or_when_the_fork_has_one() {
        let dirs = Dirs::new("skip");
        assert_eq!(run(&dirs, true, "y\n").0, Outcome::Skipped);

        write_upstream(&dirs);
        let (outcome, prompt) = run(&dirs, false, "y\n");
        assert_eq!(outcome, Outcome::Skipped);
        assert!(prompt.is_empty());
        assert!(!dirs.target().join(DECISION_FILE).exists());

        std::fs::create_dir_all(dirs.target()).unwrap();
        std::fs::write(dirs.target().join(SESSION_FILE), "{}").unwrap();
        assert_eq!(run(&dirs, true, "y\n").0, Outcome::Skipped);
    }

    #[test]
    fn an_existing_fork_config_is_kept() {
        let dirs = Dirs::new("config");
        write_upstream(&dirs);
        std::fs::create_dir_all(dirs.target()).unwrap();
        std::fs::write(dirs.target().join(CONFIG_FILE), "[keys]\n").unwrap();

        assert_eq!(run(&dirs, true, "yes\n").0, Outcome::Imported);

        assert_eq!(
            std::fs::read_to_string(dirs.target().join(CONFIG_FILE)).unwrap(),
            "[keys]\n"
        );
    }
}
