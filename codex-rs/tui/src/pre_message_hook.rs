use std::io::Read;
use std::io::Write;
use std::process::Child;
use std::process::ChildStdout;
use std::process::Command;
use std::process::ExitStatus;
use std::process::Stdio;
use std::thread;
use std::time::Duration;
use std::time::Instant;

use tracing::warn;

const HOOK_TIMEOUT: Duration = Duration::from_secs(1);
const MAX_OUTPUT_BYTES: usize = 2 * 1024 * 1024;
const POLL_INTERVAL: Duration = Duration::from_millis(10);

pub fn run_pre_message_hook(hook_cmd: &str, original_text: &str) -> String {
    let mut command = Command::new(hook_cmd);
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(err) => {
            warn!(
                ?err,
                command = hook_cmd,
                "pre_message_hook failed to spawn; using original text"
            );
            return original_text.to_string();
        }
    };

    {
        let Some(mut stdin) = child.stdin.take() else {
            warn!(
                command = hook_cmd,
                "pre_message_hook missing stdin handle; using original text"
            );
            let _ = child.kill();
            let _ = child.wait();
            return original_text.to_string();
        };

        if let Err(err) = stdin.write_all(original_text.as_bytes()) {
            warn!(
                ?err,
                command = hook_cmd,
                "pre_message_hook failed to write stdin; using original text"
            );
            let _ = child.kill();
            let _ = child.wait();
            return original_text.to_string();
        }
    }

    let Some(stdout) = child.stdout.take() else {
        warn!(
            command = hook_cmd,
            "pre_message_hook missing stdout handle; using original text"
        );
        let _ = child.kill();
        let _ = child.wait();
        return original_text.to_string();
    };

    let reader_handle = thread::spawn(move || read_hook_output(stdout, MAX_OUTPUT_BYTES));

    let (status, timed_out) = wait_for_child(&mut child, hook_cmd);

    let stdout_result = reader_handle
        .join()
        .map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::Other,
                "pre_message_hook stdout reader panicked",
            )
        })
        .and_then(|result| result);

    if timed_out {
        warn!(
            command = hook_cmd,
            "pre_message_hook timed out after {:?}; using original text", HOOK_TIMEOUT
        );
        return original_text.to_string();
    }

    let (stdout_bytes, truncated) = match stdout_result {
        Ok(value) => value,
        Err(err) => {
            warn!(
                ?err,
                command = hook_cmd,
                "pre_message_hook failed to read stdout; using original text"
            );
            return original_text.to_string();
        }
    };

    if truncated {
        warn!(
            command = hook_cmd,
            "pre_message_hook output exceeded limit of {} bytes; using original text",
            MAX_OUTPUT_BYTES
        );
        return original_text.to_string();
    }

    let Some(status) = status else {
        warn!(
            command = hook_cmd,
            "pre_message_hook did not exit cleanly; using original text"
        );
        return original_text.to_string();
    };

    if !status.success() {
        warn!(
            command = hook_cmd,
            exit_code = status.code(),
            "pre_message_hook exited non-zero; using original text"
        );
        return original_text.to_string();
    }

    if stdout_bytes.is_empty() {
        return original_text.to_string();
    }

    let mut output = match String::from_utf8(stdout_bytes) {
        Ok(output) => output,
        Err(err) => {
            warn!(
                ?err,
                command = hook_cmd,
                "pre_message_hook emitted invalid UTF-8; using original text"
            );
            return original_text.to_string();
        }
    };

    if output.ends_with('\n') {
        output.pop();
        if output.ends_with('\r') {
            output.pop();
        }
    }

    if output.is_empty() {
        return original_text.to_string();
    }

    output
}

fn wait_for_child(child: &mut Child, hook_cmd: &str) -> (Option<ExitStatus>, bool) {
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return (Some(status), false),
            Ok(None) => {
                if start.elapsed() >= HOOK_TIMEOUT {
                    if let Err(err) = child.kill() {
                        warn!(
                            ?err,
                            command = hook_cmd,
                            "pre_message_hook failed to kill timed out hook"
                        );
                    }
                    let _ = child.wait();
                    return (None, true);
                }
                thread::sleep(POLL_INTERVAL);
            }
            Err(err) => {
                warn!(
                    ?err,
                    command = hook_cmd,
                    "pre_message_hook failed while waiting; using original text"
                );
                let _ = child.kill();
                let _ = child.wait();
                return (None, false);
            }
        }
    }
}

fn read_hook_output(mut stdout: ChildStdout, max_bytes: usize) -> std::io::Result<(Vec<u8>, bool)> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    let mut truncated = false;

    loop {
        let read = stdout.read(&mut chunk)?;
        if read == 0 {
            break;
        }

        let remaining = max_bytes.saturating_sub(buffer.len());
        if remaining > 0 {
            let to_take = remaining.min(read);
            buffer.extend_from_slice(&chunk[..to_take]);
            if read > remaining {
                truncated = true;
            }
        } else {
            truncated = true;
        }
    }

    Ok((buffer, truncated))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    use tempfile::NamedTempFile;
    use tempfile::TempPath;

    fn write_hook(contents: &str) -> std::io::Result<TempPath> {
        use std::os::unix::fs::PermissionsExt;

        let script = NamedTempFile::new()?;
        std::fs::write(script.path(), contents)?;
        let path = script.into_temp_path();
        let mut permissions = std::fs::metadata(&path)?.permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&path, permissions)?;
        Ok(path)
    }

    #[test]
    fn hook_transforms_text() -> std::io::Result<()> {
        let hook = write_hook("#!/usr/bin/env bash\ncat\nprintf '\\ntransformed'\n")?;
        let result = run_pre_message_hook(hook.to_string_lossy().as_ref(), "hello world");

        assert_eq!(result, "hello world\ntransformed");
        Ok(())
    }

    #[test]
    fn hook_empty_output_returns_original() -> std::io::Result<()> {
        let hook = write_hook("#!/usr/bin/env bash\n# no output\nexit 0\n")?;
        let result = run_pre_message_hook(hook.to_string_lossy().as_ref(), "keep me");

        assert_eq!(result, "keep me");
        Ok(())
    }

    #[test]
    fn hook_non_zero_exits_return_original() -> std::io::Result<()> {
        let hook = write_hook("#!/usr/bin/env bash\nexit 42\n")?;
        let result = run_pre_message_hook(hook.to_string_lossy().as_ref(), "original");

        assert_eq!(result, "original");
        Ok(())
    }

    #[test]
    fn hook_timeout_returns_original() -> std::io::Result<()> {
        let hook = write_hook("#!/usr/bin/env bash\nsleep 2\ncat\n")?;
        let result = run_pre_message_hook(hook.to_string_lossy().as_ref(), "timeout");

        assert_eq!(result, "timeout");
        Ok(())
    }

    #[test]
    fn hook_truncated_output_returns_original() -> std::io::Result<()> {
        let hook = write_hook("#!/usr/bin/env bash\nhead -c 3000000 </dev/zero\n")?;
        let result = run_pre_message_hook(hook.to_string_lossy().as_ref(), "truncate");

        assert_eq!(result, "truncate");
        Ok(())
    }
}
