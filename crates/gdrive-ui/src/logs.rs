use std::process::Stdio;
use std::time::Duration;

use tokio::io::AsyncReadExt;
use tokio::process::Command;

const OUTPUT_LIMIT: u64 = 256 * 1024;

#[derive(Debug)]
pub(crate) enum LogError {
    Io(std::io::Error),
    Timeout(tokio::time::error::Elapsed),
    Exit(std::process::ExitStatus),
    TooLarge,
    Encoding(std::string::FromUtf8Error),
}

impl std::fmt::Display for LogError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(_) => formatter.write_str("Could not read daemon logs. Check that journalctl is installed and the user journal is accessible."),
            Self::Timeout(_) => formatter.write_str("Reading daemon logs timed out. Retry Refresh."),
            Self::Exit(status) => write!(formatter, "journalctl failed ({status}). Check access to the user journal."),
            Self::TooLarge => formatter.write_str("Recent daemon logs exceed the viewer's 256 KiB limit. Use journalctl --user -u gdrived.service -b instead."),
            Self::Encoding(_) => formatter.write_str("Daemon logs contain invalid UTF-8 text."),
        }
    }
}

impl std::error::Error for LogError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(source) => Some(source),
            Self::Timeout(source) => Some(source),
            Self::Encoding(source) => Some(source),
            Self::Exit(_) | Self::TooLarge => None,
        }
    }
}

pub(crate) async fn read() -> Result<String, LogError> {
    let mut command = Command::new("journalctl");
    command.args([
        "--user",
        "--unit=gdrived.service",
        "--boot",
        "--lines=200",
        "--no-pager",
        "--quiet",
        "--all",
        "--output=short-iso",
    ]);
    run(command, Duration::from_secs(5)).await
}

async fn run(mut command: Command, deadline: Duration) -> Result<String, LogError> {
    let mut child = command
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(LogError::Io)?;
    let mut stdout = child
        .stdout
        .take()
        .expect("piped journal stdout")
        .take(OUTPUT_LIMIT + 1);
    let mut output = Vec::new();
    let result = tokio::time::timeout(deadline, async {
        stdout
            .read_to_end(&mut output)
            .await
            .map_err(LogError::Io)?;
        if output.len() as u64 > OUTPUT_LIMIT {
            return Err(LogError::TooLarge);
        }
        let status = child.wait().await.map_err(LogError::Io)?;
        if !status.success() {
            return Err(LogError::Exit(status));
        }
        Ok(())
    })
    .await
    .map_err(LogError::Timeout)
    .and_then(|result| result);
    if let Err(error) = result {
        match tokio::time::timeout(Duration::from_secs(2), child.kill()).await {
            Ok(Ok(())) => {}
            Ok(Err(source)) => tracing::warn!(%source, "could not reap journal reader"),
            Err(_) => tracing::warn!("journal reader cleanup timed out"),
        }
        return Err(error);
    }
    String::from_utf8(output).map_err(LogError::Encoding)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::error::Error;

    fn shell(script: &str) -> Command {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", script]);
        command
    }

    #[tokio::test]
    async fn journal_text_is_literal_and_empty_is_not_failure() {
        assert_eq!(
            run(
                shell("printf '<b>daemon error</b>\\n'"),
                Duration::from_secs(1)
            )
            .await
            .unwrap(),
            "<b>daemon error</b>\n"
        );
        assert_eq!(
            run(shell("exit 0"), Duration::from_secs(1)).await.unwrap(),
            ""
        );
        assert!(matches!(
            run(shell("exit 1"), Duration::from_secs(1)).await,
            Err(LogError::Exit(_))
        ));
        let error = run(
            Command::new("/nonexistent/g-client-journal"),
            Duration::from_secs(1),
        )
        .await
        .unwrap_err();
        assert!(matches!(error, LogError::Io(_)));
        assert!(error.source().is_some());
        let error = run(shell("printf '\\377'"), Duration::from_secs(1))
            .await
            .unwrap_err();
        assert!(matches!(error, LogError::Encoding(_)));
        assert!(error.source().is_some());
    }

    #[tokio::test]
    async fn oversized_and_stalled_readers_fail_with_bounded_cleanup() {
        assert!(matches!(
            run(shell("head -c 262145 /dev/zero"), Duration::from_secs(1)).await,
            Err(LogError::TooLarge)
        ));
        let start = tokio::time::Instant::now();
        let error = run(shell("exec sleep 30"), Duration::from_millis(50))
            .await
            .unwrap_err();
        assert!(matches!(error, LogError::Timeout(_)));
        assert!(error.source().is_some());
        assert!(start.elapsed() < Duration::from_secs(3));
    }

    #[tokio::test]
    async fn cancellation_reaps_the_owned_journal_reader() {
        let directory = std::env::temp_dir().join(format!(
            "gdrive-journal-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&directory).unwrap();
        let pidfile = directory.join("pid");
        let mut command = shell("echo $$ > \"$1\"; exec sleep 30");
        command.arg("journal-fixture").arg(&pidfile);
        let task = tokio::spawn(run(command, Duration::from_secs(5)));
        let pid: libc::pid_t = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Ok(text) = std::fs::read_to_string(&pidfile) {
                    if let Ok(pid) = text.trim().parse() {
                        break pid;
                    }
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        tokio::time::timeout(Duration::from_secs(2), async {
            while unsafe { libc::kill(pid, 0) } == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ESRCH)
        );
        std::fs::remove_file(pidfile).unwrap();
        std::fs::remove_dir(directory).unwrap();
    }
}
