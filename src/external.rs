//! Detection and launching of external programs (VLC, mpv, yt-dlp).

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result};

#[derive(Debug, Clone)]
pub struct Player {
    pub name: &'static str,
    pub path: PathBuf,
}

/// Searches `PATH` and the folder of the executable for a program.
pub fn find_executable(name: &str) -> Option<PathBuf> {
    let file = if cfg!(windows) { format!("{name}.exe") } else { name.to_string() };
    let exe_dir = std::env::current_exe().ok().and_then(|p| p.parent().map(Path::to_path_buf));
    let path_dirs = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect::<Vec<_>>())
        .unwrap_or_default();
    exe_dir
        .into_iter()
        .chain(path_dirs)
        .map(|dir| dir.join(&file))
        .find(|p| p.is_file())
}

/// Finds an installed media player. VLC is preferred, mpv is the alternative.
pub fn find_player() -> Option<Player> {
    #[cfg(windows)]
    {
        let candidates = [
            ("VLC", r"C:\Program Files\VideoLAN\VLC\vlc.exe"),
            ("VLC", r"C:\Program Files (x86)\VideoLAN\VLC\vlc.exe"),
        ];
        for (name, path) in candidates {
            if Path::new(path).is_file() {
                return Some(Player { name, path: PathBuf::from(path) });
            }
        }
    }
    if let Some(path) = find_executable("vlc") {
        return Some(Player { name: "VLC", path });
    }
    find_executable("mpv").map(|path| Player { name: "mpv", path })
}

/// Opens files or URLs in the player without waiting for it.
pub fn open_in_player(player: &Player, items: &[String], title: Option<&str>) -> Result<()> {
    let mut cmd = Command::new(&player.path);
    if let Some(title) = title {
        match player.name {
            "VLC" => cmd.arg(format!("--meta-title={title}")),
            _ => cmd.arg(format!("--force-media-title={title}")),
        };
    }
    cmd.args(items).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    detach(&mut cmd);
    cmd.spawn().with_context(|| format!("Failed to start {}", player.name))?;
    Ok(())
}

#[cfg(unix)]
fn detach(cmd: &mut Command) {
    use std::os::unix::process::CommandExt;
    // Own process group, so the player survives when the app is closed.
    cmd.process_group(0);
}

#[cfg(windows)]
fn detach(cmd: &mut Command) {
    use std::os::windows::process::CommandExt;
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    cmd.creation_flags(DETACHED_PROCESS);
}

/// Prevents a console window from flashing up for command line tools on Windows.
pub fn hide_console(cmd: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    let _ = cmd;
}
