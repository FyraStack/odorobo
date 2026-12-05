use stable_eyre::{Result, eyre::eyre};
use std::{process::Output, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::{Child, Command},
};

pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);
// open-iscsi defaults retry a login for about 120s before giving up
pub const ISCSI_LOGIN_TIMEOUT: Duration = Duration::from_secs(150);
// krbd waits up to its 60s mount_timeout for the cluster during a map
pub const RBD_MAP_TIMEOUT: Duration = Duration::from_secs(90);
const REAP_TIMEOUT: Duration = Duration::from_secs(2);
const OUTPUT_LIMIT: usize = 64 * 1024;

struct RunningCommand {
    child: Option<Child>,
    process_group_id: i32,
}

impl RunningCommand {
    fn mark_reaped(&mut self) {
        self.child.take();
    }

    fn kill_process_group(&mut self) {
        // SAFETY: spawn put the child in a new group whose id is its PID.
        // That id is always positive, so this can't hit our own process group
        unsafe {
            libc::kill(
                self.process_group_id
                    .checked_neg()
                    .expect("positive child PID"),
                libc::SIGKILL,
            )
        };
        if let Some(child) = &mut self.child {
            _ = child.start_kill();
        }
    }

    async fn kill_and_reap(&mut self) {
        self.kill_process_group();
        let child = self.child.as_mut().expect("running child");
        if let Ok(Ok(_)) = tokio::time::timeout(REAP_TIMEOUT, child.wait()).await {
            self.mark_reaped();
        } else {
            let unreaped = self.child.take().expect("running child");
            reap_in_background(unreaped);
        }
    }
}

fn reap_in_background(mut child: Child) {
    tokio::spawn(async move {
        _ = child.wait().await;
    });
}

impl Drop for RunningCommand {
    fn drop(&mut self) {
        if self.child.is_some() {
            self.kill_process_group();
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Truncation {
    Rejected,
    Allowed,
}

async fn capture(
    mut reader: impl AsyncRead + Unpin,
    truncation: Truncation,
) -> std::io::Result<Vec<u8>> {
    let mut output = Vec::new();
    let mut truncated = false;
    let mut buffer = vec![0; 8192];
    loop {
        let count = reader.read(&mut buffer).await?;
        if count == 0 {
            return if truncated && truncation == Truncation::Rejected {
                Err(std::io::Error::other("storage CLI output exceeded limit"))
            } else {
                Ok(output)
            };
        }
        let kept_after_draining = count.min(OUTPUT_LIMIT.saturating_sub(output.len()));
        truncated |= kept_after_draining != count;
        output.extend_from_slice(&buffer[..kept_after_draining]);
    }
}

pub async fn run(command: &mut Command, operation: &str) -> Result<Output> {
    run_with_timeout(command, operation, DEFAULT_TIMEOUT).await
}

pub async fn run_with_timeout(
    command: &mut Command,
    operation: &str,
    timeout: Duration,
) -> Result<Output> {
    let child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .process_group(0)
        .spawn()
        .map_err(|error| eyre!("Failed to execute {operation}: {error}"))?;
    let process_group_id =
        i32::try_from(child.id().expect("spawned child PID")).expect("kernel PID must fit pid_t");
    let mut running = RunningCommand {
        child: Some(child),
        process_group_id,
    };
    let child = running.child.as_mut().expect("running child");
    let stdout = child.stdout.take().expect("piped stdout");
    let stderr = child.stderr.take().expect("piped stderr");
    let output = tokio::time::timeout(timeout, async {
        let (stdout, stderr) = tokio::try_join!(
            capture(stdout, Truncation::Rejected),
            capture(stderr, Truncation::Allowed)
        )?;
        let status = child.wait().await?;
        Ok::<_, std::io::Error>(Output {
            status,
            stdout,
            stderr,
        })
    })
    .await;
    let error = match output {
        Ok(Ok(output)) => {
            running.mark_reaped();
            return Ok(output);
        }
        Ok(Err(error)) => eyre!("Failed to wait for {operation}: {error}"),
        Err(_) => eyre!("{operation} timed out after {timeout:?}"),
    };
    running.kill_and_reap().await;
    Err(error)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn spawn_failure_is_an_error() {
        let error = run(
            &mut Command::new("/nonexistent/odorobo-storage-cli"),
            "test spawn",
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("Failed to execute test spawn"));
    }

    #[tokio::test]
    async fn captures_success_and_nonzero_exit() {
        for code in [0, 15] {
            let output = run(
                Command::new("sh")
                    .arg("-c")
                    .arg(format!("printf stdout; printf stderr >&2; exit {code}")),
                "test exit",
            )
            .await
            .unwrap();
            assert_eq!(output.status.code(), Some(code));
            assert_eq!(output.stdout, b"stdout");
            assert_eq!(output.stderr, b"stderr");
        }
    }

    #[tokio::test]
    async fn timeout_kills_and_reaps_cli() {
        let pid_path = std::env::temp_dir().join(format!(
            "odorobo-storage-command-{}",
            ulid::Ulid::generate()
        ));
        let script = format!("echo $$ > '{}'; exec sleep 60", pid_path.display());
        let start = std::time::Instant::now();
        let error = run_with_timeout(
            Command::new("sh").arg("-c").arg(script),
            "test timeout",
            Duration::from_millis(200),
        )
        .await
        .unwrap_err();
        assert!(start.elapsed() < Duration::from_secs(5));
        assert!(error.to_string().contains("timed out"));
        let pid: i32 = tokio::fs::read_to_string(&pid_path)
            .await
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        // SAFETY: signal zero just checks if the test child PID exists
        assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ESRCH)
        );
        tokio::fs::remove_file(pid_path).await.unwrap();
    }

    #[tokio::test]
    async fn descendant_holding_pipes_cannot_defeat_deadline() {
        let start = std::time::Instant::now();
        let error = run_with_timeout(
            Command::new("sh").arg("-c").arg("sleep 60 & exit 0"),
            "test inherited pipes",
            Duration::from_millis(200),
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("timed out"));
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    #[tokio::test]
    async fn rejects_truncated_output_rather_than_hide_mappings() {
        let error = run(
            Command::new("sh").arg("-c").arg("head -c 262144 /dev/zero"),
            "test output cap",
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("output exceeded limit"));
    }
}
