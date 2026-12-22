//! Running an agent's own CLI for the parts of a conversion only it can do.

use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

/// Run `command` without input and collect its output. `label` names it in
/// errors, such as `` `codex migrate-rollouts` ``. A command that takes longer
/// than `timeout` is killed.
///
/// The output is read once the command is done, so this only fits commands
/// that print less than a pipe holds (64 KiB on Linux).
pub(crate) fn run(command: &mut Command, label: &str, timeout: Duration) -> Result<Output, String> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| {
            let program = command.get_program().display();
            format!("could not run {program}: {e}")
        })?;

    let started = Instant::now();
    while child
        .try_wait()
        .map_err(|e| format!("lost track of {label}: {e}"))?
        .is_none()
    {
        if started.elapsed() > timeout {
            // Best effort: either way the command did not do its work in time.
            child.kill().ok();
            child.wait().ok();
            return Err(format!(
                "{label} did not finish within {} seconds",
                timeout.as_secs_f64()
            ));
        }
        std::thread::sleep(Duration::from_millis(20));
    }

    child
        .wait_with_output()
        .map_err(|e| format!("could not read the output of {label}: {e}"))
}

/// The line of a failed command's error output that says what went wrong: the
/// first that starts with "error", else the last one. A bare "ERROR" is only a
/// heading.
pub(crate) fn failure_reason(output: &Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let mut lines = stderr
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.eq_ignore_ascii_case("error"));
    lines
        .clone()
        .find(|l| l.to_ascii_lowercase().starts_with("error"))
        .or_else(|| lines.next_back())
        .unwrap_or("no error output")
        .to_string()
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn sh(script: &str, timeout: Duration) -> Result<Output, String> {
        // ubs:ignore -- only runs the fixed scripts of these tests
        run(Command::new("sh").args(["-c", script]), "`sh`", timeout)
    }

    #[test]
    fn collects_the_output_of_a_finished_command() {
        let output = sh("echo out; echo err >&2; exit 3", Duration::from_secs(10)).unwrap();
        assert_eq!(output.status.code(), Some(3));
        assert_eq!(output.stdout, b"out\n");
        assert_eq!(output.stderr, b"err\n");
    }

    #[test]
    fn kills_a_command_that_takes_too_long() {
        let started = Instant::now();
        let error = sh("exec sleep 30", Duration::from_millis(100)).unwrap_err();
        assert_eq!(error, "`sh` did not finish within 0.1 seconds");
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn names_a_program_that_does_not_exist() {
        let error = run(
            &mut Command::new("/nowhere/tool"),
            "`tool`",
            Duration::from_secs(1),
        )
        .unwrap_err();
        assert!(
            error.starts_with("could not run /nowhere/tool: "),
            "{error}"
        );
    }

    #[test]
    fn the_reason_is_the_error_line_or_the_last_one() {
        let reason = |script: &str| failure_reason(&sh(script, Duration::from_secs(10)).unwrap());
        assert_eq!(
            reason("echo note >&2; echo 'Error: bad' >&2; echo help >&2"),
            "Error: bad"
        );
        assert_eq!(
            reason("echo first >&2; echo ' last ' >&2; echo >&2"),
            "last"
        );
        assert_eq!(
            reason("echo ERROR >&2; echo '  Unrecognized flag' >&2"),
            "Unrecognized flag"
        );
        assert_eq!(reason("exit 1"), "no error output");
    }
}
