//! Whether the WoW client is running from the addon's `_forever_` install. A restore is refused while it runs, because
//! WoW writes its SavedVariables again at logout and would overwrite the restored file.

use std::path::Path;
use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};

/// Whether `exe` is a WoW client executable (`Wow.exe`, `WowClassic.exe`, ...) inside `forever_dir`.
pub fn is_wow_client(exe: &Path, forever_dir: &Path) -> bool {
    let exe_text = exe.to_string_lossy().to_ascii_lowercase();
    let forever_text = forever_dir.to_string_lossy().to_ascii_lowercase();
    let name = exe
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let under_install = exe_text.starts_with(&forever_text);
    under_install && name.starts_with("wow") && name.ends_with(".exe")
}

/// Whether a WoW client from `forever_dir` is running right now. An error means the process list could not be read;
/// the caller must then treat WoW as possibly running.
pub fn wow_running(forever_dir: &Path) -> Result<bool, String> {
    let mut system = System::new().map_err(|e| e.to_string())?;
    system.refresh_processes_specifics(
        ProcessesToUpdate::All,
        true,
        ProcessRefreshKind::nothing().with_exe(UpdateKind::OnlyIfNotSet),
    );
    Ok(system
        .processes()
        .values()
        .filter_map(|process| process.exe())
        .any(|exe| is_wow_client(exe, forever_dir)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn a_wow_client_inside_the_forever_folder_counts() {
        let forever = PathBuf::from(r"C:\Games\World of Warcraft\_forever_");
        assert!(is_wow_client(&forever.join("Wow.exe"), &forever));
        assert!(is_wow_client(&forever.join("WowClassic.exe"), &forever));
    }

    #[test]
    fn other_programs_and_other_installs_do_not_count() {
        let forever = PathBuf::from(r"C:\Games\World of Warcraft\_forever_");
        assert!(!is_wow_client(&forever.join("Launcher.exe"), &forever));
        assert!(!is_wow_client(
            Path::new(r"C:\Games\World of Warcraft\_retail_\Wow.exe"),
            &forever
        ));
        assert!(!is_wow_client(Path::new(r"D:\Tools\Wow.exe"), &forever));
    }
}
