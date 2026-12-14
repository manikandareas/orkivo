//! Settings → Uninstall Orkivo: removes the program the way it was installed. A copy installed by
//! install.sh (AppImage or ~/Applications/Orkivo.app) is deleted; the Windows installer's own
//! uninstaller is run; system packages (.deb, MSI) only get instructions. Provider accounts are
//! never touched; Orkivo's own data is removed only when the user asks.

use crate::{ChatRuns, IpcError, R, Sup};
use serde::Serialize;
use std::path::{Path, PathBuf};
use tauri::{AppHandle, Manager, Runtime, State};

#[derive(Debug, PartialEq, Eq)]
enum Plan {
    /// Delete these files or folders.
    Remove(Vec<PathBuf>),
    /// Run the Windows installer's uninstaller.
    Run(PathBuf),
    /// Orkivo cannot remove itself; tell the user how.
    Manual(String),
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct UninstallInfo {
    /// "remove", "uninstaller" or "manual".
    method: &'static str,
    /// The paths removed, the uninstaller, or the instructions.
    detail: String,
}

fn failed(message: impl ToString) -> IpcError {
    IpcError {
        code: "UNINSTALL_FAILED",
        message: message.to_string(),
    }
}

/// How this copy of Orkivo is removed, from where it runs. `appimage` is `$APPIMAGE`.
fn plan(os: &str, exe: &Path, appimage: Option<&Path>, home: Option<&Path>) -> Plan {
    match os {
        "linux" => match appimage {
            Some(file) => {
                let mut paths = vec![file.to_path_buf()];
                // install.sh also adds a menu entry and an icon next to ~/.local/bin/orkivo.
                if let Some(h) = home.filter(|h| file == h.join(".local/bin/orkivo")) {
                    paths.push(h.join(".local/share/applications/orkivo.desktop"));
                    paths.push(h.join(".local/share/icons/hicolor/256x256/apps/orkivo.png"));
                }
                Plan::Remove(paths)
            }
            None if exe.starts_with("/usr") => Plan::Manual(
                "Orkivo was installed as a system package. Remove it with: sudo apt remove orkivo"
                    .into(),
            ),
            None => Plan::Manual(format!("Delete the Orkivo program file: {}", exe.display())),
        },
        "macos" => match exe
            .ancestors()
            .find(|p| p.extension().is_some_and(|e| e == "app"))
        {
            Some(bundle) => Plan::Remove(vec![bundle.to_path_buf()]),
            None => Plan::Manual(format!("Delete the Orkivo program: {}", exe.display())),
        },
        _ => match exe.parent().map(|d| d.join("uninstall.exe")) {
            Some(u) if u.is_file() => Plan::Run(u),
            _ => Plan::Manual(
                "Open Windows Settings → Apps → Installed apps, choose Orkivo and Uninstall."
                    .into(),
            ),
        },
    }
}

fn current_plan() -> R<Plan> {
    let exe = std::env::current_exe().map_err(failed)?;
    let appimage = std::env::var_os("APPIMAGE").map(PathBuf::from);
    let home = std::env::var_os("HOME").map(PathBuf::from);
    Ok(plan(
        std::env::consts::OS,
        &exe,
        appimage.as_deref(),
        home.as_deref(),
    ))
}

#[tauri::command]
pub(crate) fn uninstall_info() -> R<UninstallInfo> {
    Ok(match current_plan()? {
        Plan::Remove(paths) => UninstallInfo {
            method: "remove",
            detail: paths
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join("\n"),
        },
        Plan::Run(u) => UninstallInfo {
            method: "uninstaller",
            detail: u.display().to_string(),
        },
        Plan::Manual(hint) => UninstallInfo {
            method: "manual",
            detail: hint,
        },
    })
}

/// Removes the program (and, with `delete_data`, Orkivo's data folder), then quits. With
/// `delete_data` the frontend first clears stored secrets and records through `delete_all_data`.
#[tauri::command]
pub(crate) fn uninstall_app<Rt: Runtime>(
    app: AppHandle<Rt>,
    sup: State<'_, Sup>,
    runs: State<'_, ChatRuns>,
    delete_data: bool,
) -> R<()> {
    if !sup.active_ids().is_empty() || !runs.is_idle() {
        return Err(failed(
            "Stop active sessions and chat replies before uninstalling Orkivo.",
        ));
    }
    let plan = current_plan()?;
    if let Plan::Manual(hint) = &plan {
        return Err(failed(hint));
    }
    // Their approval helper is Orkivo's own executable, which Windows cannot remove while it runs.
    orkivo_core::engine::claude::close_idle(None);
    match plan {
        Plan::Remove(paths) => {
            for p in paths {
                let result = if p.is_dir() {
                    std::fs::remove_dir_all(&p)
                } else {
                    std::fs::remove_file(&p)
                };
                match result {
                    Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                        return Err(failed(format!("cannot remove {}: {e}", p.display())));
                    }
                    _ => {}
                }
            }
        }
        Plan::Run(u) => {
            // Silent; Orkivo quits right after so the uninstaller can replace nothing in use.
            std::process::Command::new(u)
                .arg("/S")
                .spawn()
                .map_err(failed)?;
        }
        Plan::Manual(_) => unreachable!(),
    }
    // After the program, so a failed removal never leaves the user without their data.
    if delete_data {
        // Best effort: on Windows the open database cannot be deleted until Orkivo quits.
        if let Ok(dir) = app.path().app_data_dir() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
    let handle = app.clone();
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(300));
        handle.exit(0);
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plans_follow_how_orkivo_was_installed() {
        let home = Path::new("/home/me");
        let installed = Path::new("/home/me/.local/bin/orkivo");
        assert_eq!(
            plan(
                "linux",
                Path::new("/tmp/.mount_x/orkivo"),
                Some(installed),
                Some(home)
            ),
            Plan::Remove(vec![
                installed.into(),
                "/home/me/.local/share/applications/orkivo.desktop".into(),
                "/home/me/.local/share/icons/hicolor/256x256/apps/orkivo.png".into(),
            ])
        );
        let loose = Path::new("/home/me/Downloads/Orkivo.AppImage");
        assert_eq!(
            plan(
                "linux",
                Path::new("/tmp/.mount_x/orkivo"),
                Some(loose),
                Some(home)
            ),
            Plan::Remove(vec![loose.into()])
        );
        assert!(matches!(
            plan("linux", Path::new("/usr/bin/orkivo"), None, Some(home)),
            Plan::Manual(h) if h.contains("apt remove")
        ));
        assert_eq!(
            plan(
                "macos",
                Path::new("/Users/me/Applications/Orkivo.app/Contents/MacOS/orkivo"),
                None,
                None
            ),
            Plan::Remove(vec!["/Users/me/Applications/Orkivo.app".into()])
        );
        assert!(matches!(
            plan(
                "windows",
                Path::new("/nonexistent/Orkivo/orkivo.exe"),
                None,
                None
            ),
            Plan::Manual(_)
        ));
    }
}
