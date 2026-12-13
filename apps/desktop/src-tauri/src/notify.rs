//! System notifications, shown over other apps while Orkivo is not the active window (ADR 0023).
//! Only Rust can send them: the webview has no permission for the plugin's own commands.

use crate::{IpcError, R};
use tauri::{AppHandle, Emitter, Manager, Runtime};
use tauri_plugin_notification::NotificationExt;

const MAX_TITLE: usize = 100;
const MAX_BODY: usize = 300;

/// Plain, bounded text. Linux notification servers read the body as markup.
fn body_text(text: &str) -> String {
    let text: String = text.chars().take(MAX_BODY).collect();
    if cfg!(target_os = "linux") {
        text.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
    } else {
        text
    }
}

/// Shows a system notification unless the user is in Orkivo already; true when it was sent.
/// A click brings Orkivo forward and emits `notification-open` with `target`.
#[tauri::command]
pub(crate) async fn notify_away<Rt: Runtime>(
    app: AppHandle<Rt>,
    title: String,
    body: String,
    target: Option<String>,
) -> R<bool> {
    let focused = app
        .get_webview_window("main")
        .is_some_and(|w| w.is_focused().unwrap_or(false));
    if focused {
        return Ok(false);
    }
    app.notification()
        .builder()
        .title(title.chars().take(MAX_TITLE).collect::<String>())
        .body(body_text(&body))
        .extra("target", target)
        .show()
        .map_err(|e| IpcError {
            code: "NOTIFICATION_FAILED",
            message: e.to_string(),
        })?;
    Ok(true)
}

/// Handles clicks on notifications.
pub(crate) fn listen<Rt: Runtime>(app: &AppHandle<Rt>) {
    let handle = app.clone();
    let _ = app.notification().on_action(move |action| {
        if let Some(w) = handle.get_webview_window("main") {
            let _ = w.unminimize();
            let _ = w.show();
            let _ = w.set_focus();
        }
        let target = action
            .notification()
            .and_then(|n| n.extra().get("target"))
            .and_then(|t| t.as_str());
        if let Some(target) = target {
            let _ = handle.emit_to("main", "notification-open", target);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn body_is_bounded_and_not_markup() {
        assert_eq!(body_text(&"é".repeat(1000)).chars().count(), MAX_BODY);
        let shown = body_text("<b>Budget</b> & plan");
        if cfg!(target_os = "linux") {
            assert_eq!(shown, "&lt;b&gt;Budget&lt;/b&gt; &amp; plan");
        } else {
            assert_eq!(shown, "<b>Budget</b> & plan");
        }
    }
}
