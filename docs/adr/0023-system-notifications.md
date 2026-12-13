# ADR 0023: System notifications

Status: Accepted · Date: 2026-12-13

## Context
Chat and agent notices were toasts inside Orkivo's window. Someone working in another app did not see that a chat waited for Allow / Deny. The sounds were also too quiet (peak at 10% of full scale) and too short (0.28 s) to notice.

## Decision
- Every notice that shows a toast also sends a system notification while Orkivo is not the active window: a chat or agent that asks or finishes, errors, and a new Orkivo release (once per version while Orkivo runs). In the active window only the toast shows.
- `tauri-plugin-notification` (MIT or Apache-2.0, the official Tauri plugin) covers Linux, Windows and macOS and reports clicks. The webview gets no permission for the plugin; it calls `notify_away`, which checks the window's focus, bounds the text and escapes markup on Linux.
- A notification shows the chat's title, the workspace and account, or the error text. It never shows the command or file an approval is about, and it has no Allow / Deny buttons: the user decides in Orkivo, where the details are.
- A click brings Orkivo forward and opens the chat or session.
- Orkivo plays its own sound on every system, so the notification itself is sent without one. The sounds peak at 80% of full scale and start with 0.25 s of silence, because a sleeping speaker drops the beginning.

## Consequences
- The system decides how notifications look and how long they stay, and can hide them (Do Not Disturb, Focus, or notifications turned off for Orkivo). The sound still plays.
- On Wayland the desktop may refuse to bring the window forward after a click and mark it in the taskbar instead.
- On Windows, notifications carry Orkivo's name only in an installed copy.
