//! Portable child-process invocation with a sanitized, deterministic environment.

use std::ffi::{OsStr, OsString};
use std::io::ErrorKind;
use std::path::Path;
use std::process::Command;

use crate::error::{CommandOutput, Result, TestError};

/// Git variables inherited from an outer test/CI environment that must not leak into fixtures.
const INHERITED_GIT_VARS: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_COMMON_DIR",
    "GIT_NAMESPACE",
    "GIT_CEILING_DIRECTORIES",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
    "GIT_AUTHOR_NAME",
    "GIT_AUTHOR_EMAIL",
    "GIT_AUTHOR_DATE",
    "GIT_COMMITTER_NAME",
    "GIT_COMMITTER_EMAIL",
    "GIT_COMMITTER_DATE",
    "GIT_SSH",
    "GIT_SSH_COMMAND",
    "GIT_ASKPASS",
];

/// Creates a portable `Command` with inherited git overrides removed.
pub(crate) fn sanitized_command(exe: &Path, cwd: &Path) -> Command {
    let mut cmd = Command::new(exe);
    cmd.current_dir(cwd);
    for key in INHERITED_GIT_VARS {
        cmd.env_remove(key);
    }
    cmd.env("GIT_TERMINAL_PROMPT", "0");
    cmd.env("GIT_CONFIG_NOSYSTEM", "1");
    cmd.env("GIT_ATTR_NOSYSTEM", "1");
    cmd.env("GIT_LFS_SKIP_SMUDGE", "1");
    cmd
}

fn tool_name(exe: &Path) -> String {
    exe.file_name().map_or_else(
        || exe.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    )
}

/// Runs the executable at `exe` with explicit arguments (never through a shell), returning the
/// captured output even when the process exits unsuccessfully.
pub(crate) fn output_exe<I, S>(
    exe: &Path,
    cwd: &Path,
    args: I,
    extra_env: &[(OsString, OsString)],
) -> Result<CommandOutput>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let mut cmd = sanitized_command(exe, cwd);
    let arg_list: Vec<OsString> = args
        .into_iter()
        .map(|a| a.as_ref().to_os_string())
        .collect();
    cmd.args(&arg_list);
    for (key, value) in extra_env {
        cmd.env(key, value);
    }
    let output = cmd.output().map_err(|e| {
        if e.kind() == ErrorKind::NotFound {
            TestError::MissingTool(tool_name(exe))
        } else {
            TestError::Io(e)
        }
    })?;
    Ok(CommandOutput {
        status: output.status,
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    })
}

/// Runs the executable at `exe` and turns a non-zero exit into [`TestError::Command`].
pub(crate) fn run_exe<I, S>(
    exe: &Path,
    cwd: &Path,
    args: I,
    extra_env: &[(OsString, OsString)],
) -> Result<CommandOutput>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let arg_list: Vec<OsString> = args
        .into_iter()
        .map(|a| a.as_ref().to_os_string())
        .collect();
    let result = output_exe(exe, cwd, &arg_list, extra_env)?;
    if result.success() {
        return Ok(result);
    }
    Err(TestError::Command(Box::new(crate::error::CommandFailure {
        program: tool_name(exe),
        args: arg_list
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect(),
        cwd: cwd.to_path_buf(),
        status: Some(result.status),
        stdout: result.stdout,
        stderr: result.stderr,
    })))
}

/// Runs `program` (looked up on `PATH`) with explicit arguments, returning output even on failure.
pub(crate) fn output<I, S>(
    program: &'static str,
    cwd: &Path,
    args: I,
    extra_env: &[(OsString, OsString)],
) -> Result<CommandOutput>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    output_exe(Path::new(program), cwd, args, extra_env)
}

/// Runs `program` (looked up on `PATH`) and turns a non-zero exit into [`TestError::Command`].
pub(crate) fn run<I, S>(
    program: &'static str,
    cwd: &Path,
    args: I,
    extra_env: &[(OsString, OsString)],
) -> Result<CommandOutput>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let arg_list: Vec<OsString> = args
        .into_iter()
        .map(|a| a.as_ref().to_os_string())
        .collect();
    let result = output_exe(Path::new(program), cwd, &arg_list, extra_env)?;
    if result.success() {
        return Ok(result);
    }
    Err(TestError::Command(Box::new(crate::error::CommandFailure {
        program: program.to_owned(),
        args: arg_list
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect(),
        cwd: cwd.to_path_buf(),
        status: Some(result.status),
        stdout: result.stdout,
        stderr: result.stderr,
    })))
}
