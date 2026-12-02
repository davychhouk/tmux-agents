use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

const TIMEOUT: Duration = Duration::from_millis(300);

/// Last 40 lines of the nvim terminal buffer running `agent`: its own screen,
/// readable even while the buffer is hidden (#21). `chain` is the agent and
/// its ancestors; the buffer's job may be a shell above the agent.
pub fn screen(agent: u32, chain: &[u32]) -> Option<String> {
    let socket = nvim_socket(agent)?;
    let pids = chain
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(",");
    let expr = format!(
        r#"luaeval("(function(pids) for _, b in ipairs(vim.api.nvim_list_bufs()) do if vim.tbl_contains(pids, vim.b[b].terminal_job_pid) then local n = vim.api.nvim_buf_line_count(b) return table.concat(vim.api.nvim_buf_get_lines(b, math.max(0, n - 40), n, false), '\\n') end end return '' end)(_A)", [{pids}])"#
    );
    let out = run(Command::new("nvim").args([
        "--clean",
        "--headless",
        "--server",
        &socket,
        "--remote-expr",
        &expr,
    ]))?;
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    (!text.trim().is_empty()).then_some(text)
}

/// `$NVIM`, which nvim sets for every job in its terminal buffers.
fn nvim_socket(pid: u32) -> Option<String> {
    let out = run(Command::new("ps").args(["eww", "-o", "command=", "-p", &pid.to_string()]))?;
    String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .find_map(|t| t.strip_prefix("NVIM="))
        .map(str::to_string)
}

/// `cmd`'s output if it succeeds within `TIMEOUT`; a busy nvim mustn't stall the sidebar.
fn run(cmd: &mut Command) -> Option<Output> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let start = Instant::now();
    while child.try_wait().ok()?.is_none() {
        if start.elapsed() > TIMEOUT {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let out = child.wait_with_output().ok()?;
    out.status.success().then_some(out)
}
