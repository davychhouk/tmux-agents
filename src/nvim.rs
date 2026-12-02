use std::io::Read;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

const TIMEOUT: Duration = Duration::from_millis(300);

/// Last 40 lines of the nvim terminal buffer running `agent`: its own screen,
/// readable even while the buffer is hidden (#21). `chain` is the agent and
/// its ancestors; the buffer's job may be a shell above the agent.
pub fn screen(agent: u32, chain: &[u32]) -> Option<String> {
    let (socket, tty) = job_env(agent)?;
    let rows = tty_rows(&tty)?;
    let pids = chain
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(",");
    // Only the live screen (the buffer's last `rows` lines), never scrollback.
    let expr = format!(
        r#"luaeval("(function(pids, rows) for _, b in ipairs(vim.api.nvim_list_bufs()) do if vim.tbl_contains(pids, vim.b[b].terminal_job_pid) then return table.concat(vim.api.nvim_buf_get_lines(b, -rows - 1, -1, false), '\\n') end end return '' end)(_A[1], _A[2])", [[{pids}], {rows}])"#
    );
    let out = run(Command::new("nvim")
        .args([
            "--clean",
            "--headless",
            "--server",
            &socket,
            "--remote-expr",
            &expr,
        ])
        .stdin(Stdio::null()))?;
    screen_tail(&String::from_utf8_lossy(&out.stdout))
}

/// The screen's last 40 lines above the blank rows nvim keeps below the cursor.
fn screen_tail(screen: &str) -> Option<String> {
    let lines: Vec<&str> = screen.trim_end().lines().collect();
    let tail = lines[lines.len().saturating_sub(40)..].join("\n");
    (!tail.is_empty()).then_some(tail)
}

/// `$NVIM`, which nvim sets for every job in its terminal buffers, and the
/// job's tty path.
fn job_env(pid: u32) -> Option<(String, String)> {
    let out = run(Command::new("ps")
        .args(["eww", "-o", "tty=,command=", "-p", &pid.to_string()])
        .stdin(Stdio::null()))?;
    let out = String::from_utf8_lossy(&out.stdout);
    let mut words = out.split_whitespace();
    let tty = format!("/dev/{}", words.next()?);
    let socket = words.find_map(|t| t.strip_prefix("NVIM="))?;
    Some((socket.to_string(), tty))
}

/// Row count of `tty`, i.e. the height of the terminal buffer's screen.
fn tty_rows(tty: &str) -> Option<usize> {
    let out = run(Command::new("stty")
        .arg("size")
        .stdin(std::fs::File::open(tty).ok()?))?;
    String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .next()?
        .parse()
        .ok()
        .filter(|&rows| rows > 0)
}

/// `cmd`'s output if it succeeds within `TIMEOUT`; a busy nvim mustn't stall the sidebar.
fn run(cmd: &mut Command) -> Option<Output> {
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
    let start = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().ok()? {
            break status;
        }
        if start.elapsed() > TIMEOUT {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        std::thread::sleep(Duration::from_millis(5));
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
        let out = run(Command::new("head").args(["-c", "1000000", "/dev/zero"])).unwrap();
        assert_eq!(out.stdout.len(), 1_000_000);
    }
}
