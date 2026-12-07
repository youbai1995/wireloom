use std::path::Path;
use std::process::Command;
#[cfg(not(windows))]
use std::process::Stdio;

/// Opens a new, detached terminal window running `exe_path` (interactively,
/// so the user gets a normal `claude`/`codex` REPL session), optionally
/// `cd`'d into `working_dir` first, with extra `args` appended to the
/// command line and `env` vars set for the child process. The spawned
/// window is independent of agent-hub's own process — closing agent-hub
/// does not close it.
pub fn launch_terminal(
    exe_path: &Path,
    working_dir: Option<&Path>,
    args: &[String],
    env: &[(String, String)],
) -> anyhow::Result<()> {
    if !exe_path.exists() {
        anyhow::bail!("executable not found: {}", exe_path.display());
    }
    if let Some(dir) = working_dir {
        if !dir.is_dir() {
            anyhow::bail!("working directory does not exist: {}", dir.display());
        }
    }

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NEW_CONSOLE: detach into its own console window instead of
        // inheriting (and being torn down with) agent-hub's own process.
        const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;

        // `CreateProcess` (what `Command` uses under the hood) can only
        // launch actual PE binaries (.exe/.com) directly. Externally-managed
        // installs we only detect-but-never-touch — e.g. Codex via
        // `npm install -g`, which puts a `.cmd` shim on PATH, not a real
        // exe — need the command interpreter to run at all; spawning them
        // straight fails with "not a valid Win32 application" (os error
        // 193). Route those through `cmd /K`, passing the path as its own
        // argument (not hand-built into one string) so Rust's own Windows
        // arg-quoting handles it — no repeat of the earlier nested
        // start/cmd quoting bug.
        let needs_shell = exe_path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.eq_ignore_ascii_case("cmd") || e.eq_ignore_ascii_case("bat"))
            .unwrap_or(false);

        let mut cmd = if needs_shell {
            let mut c = Command::new("cmd");
            c.arg("/K").arg(exe_path);
            c
        } else {
            Command::new(exe_path)
        };
        cmd.args(args);
        cmd.envs(env.iter().map(|(k, v)| (k.as_str(), v.as_str())));
        if let Some(dir) = working_dir {
            cmd.current_dir(dir);
        }
        cmd.creation_flags(CREATE_NEW_CONSOLE).spawn()?;
        return Ok(());
    }

    #[cfg(target_os = "macos")]
    {
        let exe = exe_path.display().to_string();
        let mut script = String::new();
        for (k, v) in env {
            script.push_str(&format!(
                "export {}=\"{}\"; ",
                k,
                v.replace('\\', "\\\\").replace('"', "\\\"")
            ));
        }
        if let Some(dir) = working_dir {
            script.push_str(&format!("cd \"{}\" && ", dir.display()));
        }
        script.push_str(&format!("\"{exe}\""));
        for a in args {
            script.push_str(&format!(
                " \"{}\"",
                a.replace('\\', "\\\\").replace('"', "\\\"")
            ));
        }
        Command::new("osascript")
            .args([
                "-e",
                &format!(
                    "tell application \"Terminal\" to do script \"{}\"",
                    script.replace('\\', "\\\\").replace('"', "\\\"")
                ),
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        return Ok(());
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let exe = exe_path.display().to_string();
        let mut inner = String::new();
        for (k, v) in env {
            inner.push_str(&format!(
                "export {}=\"{}\"; ",
                k,
                v.replace('\\', "\\\\").replace('"', "\\\"")
            ));
        }
        if let Some(dir) = working_dir {
            inner.push_str(&format!("cd \"{}\" && ", dir.display()));
        }
        inner.push_str(&format!("\"{exe}\""));
        for a in args {
            inner.push_str(&format!(
                " \"{}\"",
                a.replace('\\', "\\\\").replace('"', "\\\"")
            ));
        }
        inner.push_str("; exec $SHELL");
        // Best-effort: try a handful of common terminal emulators. There is
        // no single portable way to "open a terminal" on Linux.
        for term in ["x-terminal-emulator", "gnome-terminal", "konsole", "xterm"] {
            let result = Command::new(term)
                .args(["-e", "bash", "-c", &inner])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn();
            if result.is_ok() {
                return Ok(());
            }
        }
        anyhow::bail!("no supported terminal emulator found");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_when_executable_missing() {
        let err = launch_terminal(Path::new("/does/not/exist/claude"), None, &[], &[]).unwrap_err();
        assert!(err.to_string().contains("executable not found"));
    }

    #[test]
    fn errors_when_working_dir_missing() {
        let exe = std::env::current_exe().unwrap();
        let err =
            launch_terminal(&exe, Some(Path::new("/does/not/exist/dir")), &[], &[]).unwrap_err();
        assert!(err.to_string().contains("working directory does not exist"));
    }
}
