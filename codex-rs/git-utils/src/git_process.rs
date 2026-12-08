use std::process::Output;
use std::process::Stdio;
use std::time::Duration;

use codex_protocol::shell_environment::scrub_non_inheritable_env_vars;
#[cfg(windows)]
use codex_utils_pty::JobObject;
#[cfg(unix)]
use codex_utils_pty::process_group::kill_process_group;
use tokio::io::AsyncReadExt;
use tokio::process::Child;
use tokio::process::Command;
use tokio::time::timeout;

struct KillGitProcessTreeOnDrop {
    #[cfg(unix)]
    process_id: u32,
    #[cfg(windows)]
    job: Option<JobObject>,
    #[cfg(unix)]
    armed: bool,
}

#[cfg(unix)]
impl Drop for KillGitProcessTreeOnDrop {
    fn drop(&mut self) {
        if self.armed {
            let _ = kill_process_group(self.process_id);
        }
    }
}

fn spawn_command(command: &mut Command) -> std::io::Result<(Child, KillGitProcessTreeOnDrop)> {
    #[cfg(unix)]
    command.process_group(0);
    command.kill_on_drop(true);

    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    #[cfg(windows)]
    let (child, job) = JobObject::spawn_background(command)?;
    #[cfg(not(windows))]
    let child = command.spawn()?;

    let process_tree = KillGitProcessTreeOnDrop {
        #[cfg(unix)]
        process_id: child
            .id()
            .ok_or_else(|| std::io::Error::other("spawned source command has no process ID"))?,
        #[cfg(windows)]
        job,
        #[cfg(unix)]
        armed: true,
    };

    Ok((child, process_tree))
}

async fn wait_for_command_with_timeout_output(
    mut child: Child,
    process_tree: KillGitProcessTreeOnDrop,
    timeout_duration: Duration,
) -> std::io::Result<Output> {
    #[cfg(unix)]
    let mut process_tree = process_tree;

    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| std::io::Error::other("source command stdout is not piped"))?;
    let mut stderr = child
        .stderr
        .take()
        .ok_or_else(|| std::io::Error::other("source command stderr is not piped"))?;
    let mut stdout_bytes = Vec::new();
    let mut stderr_bytes = Vec::new();
    let result = timeout(timeout_duration, async {
        tokio::try_join!(
            child.wait(),
            stdout.read_to_end(&mut stdout_bytes),
            stderr.read_to_end(&mut stderr_bytes),
        )
    })
    .await;
    let status = match result {
        Ok(result) => result?.0,
        Err(_) => {
            // Terminate transports that may still hold the pipes, then reap the direct child.
            drop(process_tree);
            let _ = child.kill().await;
            let stderr = String::from_utf8_lossy(&stderr_bytes).trim().to_owned();
            return Err(std::io::Error::new(std::io::ErrorKind::TimedOut, stderr));
        }
    };

    #[cfg(windows)]
    if let Some(job) = &process_tree.job {
        job.preserve_descendants()?;
    }

    #[cfg(unix)]
    {
        process_tree.armed = false;
    }
    Ok(Output {
        status,
        stdout: stdout_bytes,
        stderr: stderr_bytes,
    })
}

pub(crate) async fn run_git_command_with_timeout_output(
    command: &mut Command,
    timeout_duration: Duration,
) -> Option<Output> {
    scrub_non_inheritable_env_vars(command.as_std_mut());
    run_command_with_timeout_output(command, timeout_duration)
        .await
        .ok()
}

/// Captures a source command's output and terminates its process tree on timeout.
pub async fn run_command_with_timeout_output(
    command: &mut Command,
    timeout_duration: Duration,
) -> std::io::Result<Output> {
    let (child, process_tree) = spawn_command(command)?;
    wait_for_command_with_timeout_output(child, process_tree, timeout_duration).await
}

#[cfg(test)]
#[path = "git_process_tests.rs"]
mod tests;
