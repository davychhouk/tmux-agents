use std::process::Command;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum AgentKind {
    Claude,
    Codex,
}

impl AgentKind {
    pub fn label(self) -> &'static str {
        match self {
            AgentKind::Claude => "claude",
            AgentKind::Codex => "codex",
        }
    }

    fn from_command(command: &str) -> Option<Self> {
        // Interpreters whose real program is their first argument
        // (`node /path/to/claude`), not the interpreter itself.
        const INTERPRETERS: &[&str] = &[
            "node", "bun", "deno", "python", "python3", "ruby", "sh", "bash", "zsh", "fish",
        ];

        fn basename(token: &str) -> Option<&str> {
            token.rsplit('/').next()
        }
        fn kind_of(basename: &str) -> Option<AgentKind> {
            match basename {
                "claude" => Some(AgentKind::Claude),
                "codex" => Some(AgentKind::Codex),
                _ => None,
            }
        }

        let mut tokens = command.split_whitespace();
        let argv0 = basename(tokens.next()?)?;
        if let Some(kind) = kind_of(argv0) {
            return Some(kind);
        }
        if INTERPRETERS.contains(&argv0) {
            let script = tokens.find(|t| !t.starts_with('-'))?;
            return kind_of(basename(script)?);
        }
        None
    }

    pub fn from_pane_text(text: &str) -> Option<Self> {
        text.lines()
            .any(is_codex_banner)
            .then_some(AgentKind::Codex)
    }
}

/// `>_ OpenAI Codex (v0.171.0)`, bare or inside its box border; not the name in other text.
pub fn is_codex_banner(line: &str) -> bool {
    line.trim_start_matches(|c: char| c.is_whitespace() || ('\u{2500}'..='\u{257F}').contains(&c))
        .to_lowercase()
        .starts_with(">_ openai codex")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Proc {
    pub pid: u32,
    pub ppid: u32,
    pub command: String,
}

pub fn ps_snapshot() -> std::io::Result<Vec<Proc>> {
    let out = Command::new("ps")
        .args(["-eo", "pid=,ppid=,command="])
        .output()?;
    if !out.status.success() {
        return Err(std::io::Error::other(
            String::from_utf8_lossy(&out.stderr).into_owned(),
        ));
    }
    Ok(parse_ps(&String::from_utf8_lossy(&out.stdout)))
}

fn parse_ps(out: &str) -> Vec<Proc> {
    out.lines()
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            let pid = parts.next()?.parse().ok()?;
            let ppid = parts.next()?.parse().ok()?;
            let command = parts.collect::<Vec<_>>().join(" ");
            Some(Proc { pid, ppid, command })
        })
        .collect()
}

/// Every agent kind at `root` or below with its pid, e.g. claude and codex as
/// two terminal buffers in one nvim; no pid when a kind runs more than once,
/// since one row can't tell which is which. An agent's own descendants are
/// its tools (claude running `codex exec`), so the walk stops at each agent.
pub fn find_agents(procs: &[Proc], root: u32) -> Vec<(AgentKind, Option<u32>)> {
    let mut found = Vec::new();
    let mut queue = vec![root];
    while let Some(pid) = queue.pop() {
        if let Some(kind) = procs
            .iter()
            .find(|p| p.pid == pid)
            .and_then(|p| AgentKind::from_command(&p.command))
        {
            found.push((kind, pid));
            continue;
        }
        queue.extend(procs.iter().filter(|p| p.ppid == pid).map(|p| p.pid));
    }
    found.sort_unstable();
    let mut agents: Vec<(AgentKind, Option<u32>)> = Vec::new();
    for (kind, pid) in found {
        match agents.last_mut() {
            Some((k, p)) if *k == kind => *p = None,
            _ => agents.push((kind, Some(pid))),
        }
    }
    agents
}

/// The nearest nvim above `agent`, and the agent's ancestry up to the pane's
/// `root`, if that nvim sits between them: the agent runs in one of its
/// terminal buffers. An nvim above the pane (tmux started inside nvim) doesn't count.
pub fn nvim_chain(procs: &[Proc], root: u32, agent: u32) -> Option<(u32, Vec<u32>)> {
    let mut chain = ancestry(procs, agent);
    chain.truncate(chain.iter().position(|&pid| pid == root)? + 1);
    let nvim = chain[1..].iter().copied().find(|&pid| {
        procs.iter().any(|p| {
            p.pid == pid
                && p.command
                    .split_whitespace()
                    .next()
                    .and_then(|argv0| argv0.rsplit('/').next())
                    .is_some_and(|name| name.starts_with("nvim"))
        })
    })?;
    Some((nvim, chain))
}

/// `pid` and its ancestors, nearest first.
fn ancestry(procs: &[Proc], pid: u32) -> Vec<u32> {
    std::iter::successors(Some(pid), |&pid| {
        procs
            .iter()
            .find(|p| p.pid == pid)
            .map(|p| p.ppid)
            .filter(|&pp| pp > 1)
    })
    .take(64)
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(procs: &[Proc]) -> Vec<AgentKind> {
        find_agents(procs, 10).into_iter().map(|(k, _)| k).collect()
    }

    #[test]
    fn nvim_chain_stops_at_pane_root() {
        let procs = vec![
            p(5, 1, "tmux"),
            p(10, 5, "fish"),
            p(20, 10, "/opt/nvim.appimage"),
            p(21, 20, "/opt/nvim.appimage --embed"),
            p(30, 21, "fish"),
            p(40, 30, "claude"),
        ];
        // Nearest nvim: the --embed server that owns the terminal buffers.
        assert_eq!(
            nvim_chain(&procs, 10, 40),
            Some((21, vec![40, 30, 21, 20, 10]))
        );
    }

    #[test]
    fn nvim_chain_none_outside_nvim() {
        let procs = vec![p(10, 1, "fish"), p(20, 10, "claude")];
        assert_eq!(nvim_chain(&procs, 10, 20), None);
    }

    #[test]
    fn nvim_chain_ignores_nvim_above_pane() {
        // tmux started from an nvim terminal: every pane inherits its $NVIM.
        let procs = vec![p(3, 1, "nvim"), p(10, 3, "fish"), p(20, 10, "claude")];
        assert_eq!(nvim_chain(&procs, 10, 20), None);
    }

    #[test]
    fn ancestry_walks_up_to_init() {
        let procs = vec![p(10, 1, "fish"), p(20, 10, "nvim"), p(30, 20, "claude")];
        assert_eq!(ancestry(&procs, 30), [30, 20, 10]);
    }

    fn p(pid: u32, ppid: u32, command: &str) -> Proc {
        Proc {
            pid,
            ppid,
            command: command.to_string(),
        }
    }

    #[test]
    fn finds_agent_as_pane_root() {
        let procs = vec![p(10, 1, "codex")];
        assert_eq!(kinds(&procs), [AgentKind::Codex]);
    }

    #[test]
    fn finds_direct_child() {
        let procs = vec![p(10, 1, "-fish"), p(20, 10, "claude")];
        assert_eq!(kinds(&procs), [AgentKind::Claude]);
    }

    #[test]
    fn finds_agent_nested_in_nvim() {
        let procs = vec![
            p(10, 1, "-fish"),
            p(20, 10, "nvim ."),
            p(30, 20, "/bin/fish -c codex"),
            p(40, 30, "codex --model gpt-5"),
        ];
        assert_eq!(kinds(&procs), [AgentKind::Codex]);
    }

    #[test]
    fn finds_every_agent_sharing_a_pane() {
        // claude and codex as two terminal buffers in one nvim.
        let procs = vec![
            p(10, 1, "-fish"),
            p(20, 10, "nvim"),
            p(21, 20, "nvim --embed"),
            p(30, 21, "/nix/store/x/libexec/claude"),
            p(31, 21, "/nix/store/y/libexec/bin/codex"),
        ];
        assert_eq!(kinds(&procs), [AgentKind::Claude, AgentKind::Codex]);
    }

    #[test]
    fn agent_run_by_another_agent_is_its_tool() {
        // claude running `codex exec` from its Bash tool isn't a second agent.
        let procs = vec![
            p(10, 1, "fish"),
            p(20, 10, "claude"),
            p(30, 20, "zsh -c codex exec 'review'"),
            p(40, 30, "codex exec review"),
        ];
        assert_eq!(kinds(&procs), [AgentKind::Claude]);
    }

    #[test]
    fn same_kind_twice_in_a_pane_is_one_agent() {
        // Both would write the same per-kind hook option; one row.
        let procs = vec![p(10, 1, "nvim"), p(20, 10, "claude"), p(21, 10, "claude")];
        assert_eq!(kinds(&procs), [AgentKind::Claude]);
        // No pid: the row can't pick one buffer's screen.
        assert_eq!(find_agents(&procs, 10), [(AgentKind::Claude, None)]);
    }

    #[test]
    fn matches_path_basename() {
        let procs = vec![p(10, 1, "fish"), p(20, 10, "node /Users/x/.bun/bin/claude")];
        assert_eq!(kinds(&procs), [AgentKind::Claude]);
    }

    #[test]
    fn finds_codex_from_pane_text() {
        assert_eq!(
            AgentKind::from_pane_text(">_ OpenAI Codex (v0.143.0)"),
            Some(AgentKind::Codex)
        );
    }

    #[test]
    fn codex_name_in_other_text_is_not_its_banner() {
        assert_eq!(
            AgentKind::from_pane_text("notes: try OpenAI Codex later"),
            None
        );
        assert_eq!(
            AgentKind::from_pane_text("│ >_ OpenAI Codex (v0.171.0) │"),
            Some(AgentKind::Codex)
        );
    }

    #[test]
    fn no_agent() {
        let procs = vec![p(10, 1, "-fish"), p(20, 10, "vim notes.md")];
        assert_eq!(kinds(&procs), []);
    }

    #[test]
    fn skips_interpreter_flags_before_script() {
        let procs = vec![
            p(10, 1, "fish"),
            p(20, 10, "node --enable-source-maps /path/to/claude"),
        ];
        assert_eq!(kinds(&procs), [AgentKind::Claude]);
    }

    #[test]
    fn matches_inline_command_flag() {
        // `bash -lc claude`: claude is bash's -c command string, not a path.
        let procs = vec![p(10, 1, "fish"), p(20, 10, "bash -lc claude")];
        assert_eq!(kinds(&procs), [AgentKind::Claude]);
    }

    #[test]
    fn ignores_stray_arg_matching_agent_name() {
        // "codex"/"claude" as a plain argument (not argv0, not an
        // interpreter's script path) must not match.
        let procs = vec![p(10, 1, "fish"), p(20, 10, "cp draft.md codex")];
        assert_eq!(kinds(&procs), []);
    }

    #[test]
    fn ignores_other_subtrees() {
        let procs = vec![p(10, 1, "fish"), p(11, 1, "fish"), p(20, 11, "claude")];
        assert_eq!(kinds(&procs), []);
    }

    #[test]
    fn parses_ps_output() {
        let out = "  10     1 -fish\n  20    10 nvim .\n";
        let procs = parse_ps(out);
        assert_eq!(procs.len(), 2);
        assert_eq!(
            procs[1],
            Proc {
                pid: 20,
                ppid: 10,
                command: "nvim .".to_string()
            }
        );
    }
}
