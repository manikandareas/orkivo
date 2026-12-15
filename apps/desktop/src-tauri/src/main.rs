// Prevents additional console window on Windows in release, DO NOT REMOVE!!
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    #[cfg(unix)]
    if orkivo_desktop_lib::claude_usage_statusline() {
        return;
    }
    orkivo_desktop_lib::run()
}
