//! CLI argument parsing and detached daemon launch helpers.

use localshot::daemon::{self, IpcCommand};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CliAction {
    Area,
    Full,
    RecordArea,
    RecordFull,
    RecordPause,
    RecordStop,
    RecordCancel,
    Daemon,
    Quit,
    CheckUpdates,
    WaylandHelp,
    Oneshot,
}

pub fn parse_cli_args<'a, I>(args: I) -> CliAction
where
    I: IntoIterator<Item = &'a str>,
{
    let mut action = CliAction::Area;
    for arg in args {
        match arg {
            "--check-updates" | "--update" => return CliAction::CheckUpdates,
            "--wayland-help" | "--shortcuts-help" => return CliAction::WaylandHelp,
            "--quit" => return CliAction::Quit,
            "--daemon" | "--background" => action = CliAction::Daemon,
            "--full" => action = CliAction::Full,
            "--record" | "--record-full" => action = CliAction::RecordFull,
            "--record-area" => action = CliAction::RecordArea,
            "--record-pause" => action = CliAction::RecordPause,
            "--record-stop" => action = CliAction::RecordStop,
            "--record-cancel" => action = CliAction::RecordCancel,
            "--oneshot" => action = CliAction::Oneshot,
            "--area" => action = CliAction::Area,
            _ => {}
        }
    }
    action
}

pub fn spawn_detached_daemon_and_send(cmd: IpcCommand) -> Result<(), String> {
    if daemon::send_ipc_command(cmd).is_ok() {
        return Ok(());
    }

    let exe = std::env::current_exe().map_err(|e| format!("Failed to locate executable: {}", e))?;
    let mut command = std::process::Command::new(exe);
    command
        .arg("--daemon")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());

    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x08000000;
        const DETACHED_PROCESS: u32 = 0x00000008;
        command.creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS);
    }

    command
        .spawn()
        .map_err(|e| format!("Failed to start LocalShot daemon: {}", e))?;

    for _ in 0..40 {
        std::thread::sleep(std::time::Duration::from_millis(50));
        if daemon::send_ipc_command(cmd).is_ok() {
            return Ok(());
        }
    }

    Err("Timed out waiting for LocalShot daemon IPC socket".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_cli_args() {
        assert_eq!(parse_cli_args(std::iter::empty::<&str>()), CliAction::Area);
        assert_eq!(parse_cli_args(["--area"]), CliAction::Area);
        assert_eq!(parse_cli_args(["--full"]), CliAction::Full);
        assert_eq!(parse_cli_args(["--record"]), CliAction::RecordFull);
        assert_eq!(parse_cli_args(["--record-full"]), CliAction::RecordFull);
        assert_eq!(parse_cli_args(["--record-area"]), CliAction::RecordArea);
        assert_eq!(parse_cli_args(["--record-pause"]), CliAction::RecordPause);
        assert_eq!(parse_cli_args(["--record-stop"]), CliAction::RecordStop);
        assert_eq!(parse_cli_args(["--record-cancel"]), CliAction::RecordCancel);
        assert_eq!(parse_cli_args(["--daemon"]), CliAction::Daemon);
        assert_eq!(parse_cli_args(["--background"]), CliAction::Daemon);
        assert_eq!(parse_cli_args(["--quit"]), CliAction::Quit);
        assert_eq!(parse_cli_args(["--check-updates"]), CliAction::CheckUpdates);
        assert_eq!(parse_cli_args(["--update"]), CliAction::CheckUpdates);
        assert_eq!(parse_cli_args(["--wayland-help"]), CliAction::WaylandHelp);
        assert_eq!(parse_cli_args(["--shortcuts-help"]), CliAction::WaylandHelp);
        assert_eq!(parse_cli_args(["--oneshot"]), CliAction::Oneshot);
    }
}
