use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::Read;
use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};
use std::process::{Command, Output, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Budget for one agent's whole read: `ps`, `stty` and the nvim RPC together.
const TIMEOUT: Duration = Duration::from_millis(300);
/// How long a failed read is not retried, so a stuck nvim or a missing `nvim` can't cost every tick.
const COOLDOWN: Duration = Duration::from_secs(10);
/// Pids not to read for now, with when they failed: an nvim that timed out
/// (all its agents wait), or an agent whose read failed fast.
static SKIPPED: Mutex<Vec<(u32, Instant)>> = Mutex::new(Vec::new());

// Not in std; values from the platform headers. Elsewhere no flag: a wrong bit means another flag.
#[cfg(target_os = "macos")]
const O_NOCTTY: i32 = 0x20000;
#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
const O_NOCTTY: i32 = 0o400;
#[cfg(not(any(
    target_os = "macos",
    all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    )
)))]
const O_NOCTTY: i32 = 0;

/// Each lookup's screen, keyed by agent pid. Read in parallel so a refresh
/// costs one read, not one per agent. A lookup is (agent, its nvim, chain).
pub fn screens(lookups: &[(u32, u32, Vec<u32>)]) -> HashMap<u32, String> {
    std::thread::scope(|s| {
        let reads: Vec<_> = lookups
            .iter()
            .map(|(agent, nvim, chain)| (*agent, s.spawn(move || screen(*agent, *nvim, chain))))
            .collect();
        reads
            .into_iter()
            .filter_map(|(agent, read)| Some((agent, read.join().ok()??)))
            .collect()
    })
}

/// Last 40 lines of the nvim terminal buffer running `agent`: its own screen,
/// readable even while the buffer is hidden (#21). `chain` is the agent and
/// its ancestors; the buffer's job may be a shell above the agent.
fn screen(agent: u32, nvim: u32, chain: &[u32]) -> Option<String> {
    if skipped(agent) || skipped(nvim) {
        return None;
    }
    let deadline = Instant::now() + TIMEOUT;
    let screen = read_screen(agent, chain, deadline);
    if screen.is_none()
        && let Ok(mut skip) = SKIPPED.lock()
    {
        let culprit = if Instant::now() >= deadline {
            nvim
        } else {
            agent
        };
        skip.push((culprit, Instant::now()));
    }
    screen
}

fn read_screen(agent: u32, chain: &[u32], deadline: Instant) -> Option<String> {
    let (socket, tty) = job_env(agent, deadline)?;
    let rows = tty_rows(&tty, deadline)?;
    let pids = chain
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(",");
    // Only the live screen (the buffer's last `rows` lines), never scrollback.
    let expr = format!(
        r#"luaeval("(function(pids, rows) for _, b in ipairs(vim.api.nvim_list_bufs()) do if vim.tbl_contains(pids, vim.b[b].terminal_job_pid) then return table.concat(vim.api.nvim_buf_get_lines(b, -rows - 1, -1, false), '\\n') end end return '' end)(_A[1], _A[2])", [[{pids}], {rows}])"#
    );
    let out = run(
        Command::new("nvim")
            .args([
                "--clean",
                "--headless",
                "--server",
                &socket,
                "--remote-expr",
                &expr,
            ])
            .stdin(Stdio::null()),
        deadline,
    )?;
    screen_tail(&String::from_utf8_lossy(&out.stdout))
}

fn skipped(pid: u32) -> bool {
    let Ok(mut skip) = SKIPPED.lock() else {
        return false;
    };
    skip.retain(|(_, at)| at.elapsed() < COOLDOWN);
    skip.iter().any(|&(p, _)| p == pid)
}

/// The screen's last 40 lines above the blank rows nvim keeps below the cursor.
fn screen_tail(screen: &str) -> Option<String> {
    let lines: Vec<&str> = screen.trim_end().lines().collect();
    let tail = lines[lines.len().saturating_sub(40)..].join("\n");
    (!tail.is_empty()).then_some(tail)
}

/// `$NVIM`, which nvim sets for every job in its terminal buffers, and the
/// job's tty path.
fn job_env(pid: u32, deadline: Instant) -> Option<(String, String)> {
    let out = run(
        Command::new("ps")
            .args(["eww", "-o", "tty=,command=", "-p", &pid.to_string()])
            .stdin(Stdio::null()),
        deadline,
    )?;
    let out = String::from_utf8_lossy(&out.stdout);
    let (tty, rest) = out.trim().split_once(char::is_whitespace)?;
    Some((nvim_socket(rest)?, format!("/dev/{tty}")))
}

/// The `NVIM=` socket in `ps eww` output. Arguments and environment come
/// space-joined and unquoted, so a value may hold spaces and another value
/// may contain `NVIM=`: the last candidate that names an existing socket wins.
fn nvim_socket(ps_line: &str) -> Option<String> {
    let words: Vec<&str> = ps_line.split(' ').collect();
    (0..words.len()).rev().find_map(|i| {
        let first = words[i].strip_prefix("NVIM=")?;
        (i + 1..=words.len()).find_map(|end| {
            let path = std::iter::once(first)
                .chain(words[i + 1..end].iter().copied())
                .collect::<Vec<_>>()
                .join(" ");
            std::fs::metadata(&path)
                .is_ok_and(|m| m.file_type().is_socket())
                .then_some(path)
        })
    })
}

/// Row count of `tty`, i.e. the height of the terminal buffer's screen.
fn tty_rows(tty: &str, deadline: Instant) -> Option<usize> {
    let out = run(
        Command::new("stty")
            .arg("size")
            // O_NOCTTY: opening the agent's pty mustn't make it the sidebar's controlling tty.
            .stdin(
                OpenOptions::new()
                    .read(true)
                    .custom_flags(O_NOCTTY)
                    .open(tty)
                    .ok()?,
            ),
        deadline,
    )?;
    String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .next()?
        .parse()
        .ok()
        .filter(|&rows| rows > 0)
}

/// `cmd`'s output if it succeeds before `deadline`; a busy nvim mustn't stall the sidebar.
fn run(cmd: &mut Command, deadline: Instant) -> Option<Output> {
    let mut child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    // Drain stdout while waiting: output past the pipe buffer would block the child.
    let mut stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        stdout.read_to_end(&mut buf).map(|_| buf)
    });
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(5));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    };
    let stdout = reader.join().ok()?.ok()?;
    status.success().then_some(Output {
        status,
        stdout,
        stderr: Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn screen_tail_skips_padding_below_prompt() {
        let screen = format!("old\n❯ \n{}", "\n".repeat(60));
        assert_eq!(screen_tail(&screen).as_deref(), Some("old\n❯"));
    }

    #[test]
    fn screen_tail_keeps_last_40_lines() {
        let screen = (1..=50)
            .map(|i| i.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        let tail = screen_tail(&screen).unwrap();
        assert_eq!(tail.lines().next(), Some("11"));
        assert_eq!(tail.lines().last(), Some("50"));
    }

    #[test]
    fn screen_tail_none_for_blank_screen() {
        assert_eq!(screen_tail("\n  \n\n"), None);
    }

    #[test]
    fn run_reads_output_larger_than_the_pipe_buffer() {
        // Pipe buffers are 64KB; a little past that is enough to block a non-draining reader.
        // Generous deadline: this tests draining, not speed.
        let deadline = Instant::now() + Duration::from_secs(5);
        let out = run(
            Command::new("head").args(["-c", "262144", "/dev/zero"]),
            deadline,
        )
        .unwrap();
        assert_eq!(out.stdout.len(), 262_144);
    }

    #[test]
    fn nvim_socket_picks_existing_socket_with_spaces() {
        let dir = std::env::temp_dir().join(format!("tmux agents {}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("nvim sock");
        let _listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let sock = sock.to_str().unwrap();
        let line = format!("claude --resume FOO=x NVIM=/nope NVIM={sock} TERM=xterm-256color");
        assert_eq!(nvim_socket(&line).as_deref(), Some(sock));
        assert_eq!(nvim_socket("claude FOO=x NVIM=/nope TERM=xterm"), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn run_gives_up_at_deadline() {
        let start = Instant::now();
        assert!(
            run(
                Command::new("sleep").arg("5"),
                start + Duration::from_millis(50)
            )
            .is_none()
        );
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn skipped_after_failure() {
        SKIPPED.lock().unwrap().push((u32::MAX, Instant::now()));
        assert!(skipped(u32::MAX));
        assert!(!skipped(u32::MAX - 1));
    }

    #[test]
    fn fast_failure_skips_the_agent_not_its_nvim() {
        // No such process: ps fails fast.
        let (agent, nvim) = (u32::MAX - 2, u32::MAX - 3);
        assert_eq!(screen(agent, nvim, &[agent]), None);
        assert!(skipped(agent));
        assert!(!skipped(nvim));
    }
}
