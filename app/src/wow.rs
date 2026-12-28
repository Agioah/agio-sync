//! Whether the WoW client is running from the addon's `_forever_` install. A restore is refused while it runs, because
//! WoW writes its SavedVariables again at logout and would overwrite the restored file.

use std::path::{Component, Path};
use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};

fn normalized_components(path: &Path) -> Vec<String> {
    let raw = path.to_string_lossy();
    let stripped = if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        rest.to_owned()
    } else {
        raw.into_owned()
    };
    Path::new(&stripped)
        .components()
        .filter_map(|component| match component {
            Component::CurDir => None,
            other => {
                let text = other.as_os_str().to_string_lossy();
                if cfg!(windows) {
                    Some(text.to_ascii_lowercase())
                } else {
                    Some(text.into_owned())
                }
            }
        })
        .collect()
}

/// Whether `exe` is a WoW client executable (`Wow.exe`, `WowClassic.exe`, ...) inside `forever_dir`.
pub fn is_wow_client(exe: &Path, forever_dir: &Path) -> bool {
    let exe_parts = normalized_components(exe);
    let forever_parts = normalized_components(forever_dir);
    let under_install = !forever_parts.is_empty()
        && exe_parts.len() > forever_parts.len()
        && exe_parts.starts_with(&forever_parts);
    let name = exe
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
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
        assert!(is_wow_client(
            Path::new(r"\\?\C:\Games\World of Warcraft\_forever_\Wow.exe"),
            &forever
        ));
        assert!(is_wow_client(
            Path::new(r"c:\games\WORLD OF WARCRAFT\_FOREVER_\WOW.EXE"),
            Path::new(r"C:\Games\World of Warcraft\_forever_\")
        ));
    }

    #[test]
    fn other_programs_and_other_installs_do_not_count() {
        let forever = PathBuf::from(r"C:\Games\World of Warcraft\_forever_");
        assert!(!is_wow_client(&forever.join("Launcher.exe"), &forever));
        assert!(!is_wow_client(
            Path::new(r"C:\Games\World of Warcraft\_forever__alt\Wow.exe"),
            &forever
        ));
        assert!(!is_wow_client(
            Path::new(r"C:\Games\World of Warcraft\_retail_\Wow.exe"),
            &forever
        ));
        assert!(!is_wow_client(Path::new(r"D:\Tools\Wow.exe"), &forever));
    }
}
