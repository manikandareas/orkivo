//! Opens web links in the default browser and lets the browser come to the front.

use crate::{IpcError, R};
use tauri::{AppHandle, Runtime};
use tauri_plugin_opener::OpenerExt;

fn is_web_url(url: &str) -> bool {
    reqwest::Url::parse(url).is_ok_and(|u| matches!(u.scheme(), "http" | "https"))
}

// Not async: Tauri then runs it on the main thread, the only one GTK allows.
#[tauri::command]
pub(crate) fn open_link<Rt: Runtime>(app: AppHandle<Rt>, url: String) -> R<()> {
    if !is_web_url(&url) {
        return Err(orkivo_core::Error::InvalidInput("not a web link".into()).into());
    }
    #[cfg(target_os = "linux")]
    if let Some(token) = linux::activation_token()
        && linux::open(&url, &token)
    {
        return Ok(());
    }
    app.opener()
        .open_url(url, None::<&str>)
        .map_err(|e| IpcError {
            code: "OPEN_LINK_FAILED",
            message: e.to_string(),
        })
}

/// Linux desktops keep a new window behind the active one unless the app that was clicked hands
/// over a token. Windows and macOS bring the browser forward by themselves.
#[cfg(target_os = "linux")]
mod linux {
    use gtk::{gdk, gio, prelude::*};
    use std::process::Command;

    pub fn activation_token() -> Option<String> {
        let browser = gio::AppInfo::default_for_uri_scheme("https")?;
        let context = gdk::Display::default()?.app_launch_context()?;
        let token = context.startup_notify_id(Some(&browser), &[])?;
        Some(token.to_string())
    }

    pub fn open(url: &str, token: &str) -> bool {
        let Ok(mut child) = Command::new("xdg-open")
            .arg(url)
            .env("XDG_ACTIVATION_TOKEN", token)
            .env("DESKTOP_STARTUP_ID", token)
            .spawn()
        else {
            return false;
        };
        std::thread::spawn(move || child.wait());
        true
    }
}

#[cfg(test)]
mod tests {
    use super::is_web_url;

    #[test]
    fn only_web_links_open() {
        for ok in ["https://example.com/a?b=1&c", "http://localhost:3000"] {
            assert!(is_web_url(ok), "{ok}");
        }
        for bad in [
            "file:///etc/passwd",
            "javascript:alert(1)",
            "mailto:a@b.c",
            "--help",
            "",
        ] {
            assert!(!is_web_url(bad), "{bad}");
        }
    }
}
