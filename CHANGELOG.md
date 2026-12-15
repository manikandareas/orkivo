# Changelog

All notable changes to Orkivo are listed here. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and versions follow [Semantic Versioning](https://semver.org/).

## [Unreleased]

### Added
- Chats run on the providers' own protocols (`codex app-server`, and Claude Code's control protocol), so both providers now work the same way: the **Permissions** chip (Ask first, Accept edits, Auto, Full access) and **Plan** apply to Claude chats too, and Claude can run commands after you allow them.
- Chats: send a message to a running reply and the AI reads it as it works; **Fork** a chat from any reply; **Go back here** removes later messages (Claude also restores files where it kept a checkpoint); `/compact` summarizes a long chat; rename a chat from its tab.
- Chats: **Tasks** under the message box lists commands a reply left running and stops them.
- Chats: type `/` for commands and the account's Skills, and `@` to mention a file in the chat's folder; `/mcp-status` shows and reconnects MCP servers and `/memory` opens the folder's CLAUDE.md or AGENTS.md.
- Codex accounts sign in through Codex itself, without a terminal.

### Changed
- The message box was redesigned: one chip picks the account, model and reasoning level, and rarely used settings moved into the `/` menu.

### Fixed
- **Stop** answers any open approval before it interrupts, and a message sent to the reply just before Stop no longer runs afterwards.
- A chat no longer hangs when Codex exits during a reply or a sign-in.
- Codex chats could stall on commands with a lot of output.
- **Allow in this session** no longer carries over to leaving Plan or to another permission mode or account.
- A subagent's text no longer appears inside Claude's reply.
- Signing in to Codex no longer opens the browser twice on Windows, or at all after you cancelled; leaving **Accounts** cancels a sign-in that is still waiting.
- Accounts using the default login no longer pick up `CLAUDE_CONFIG_DIR` or `CODEX_HOME` from the environment Orkivo started in.
- A project's Skills folder can no longer make Orkivo read files outside it or hang on a special file.
- Two commands on the same chat (for example a reply and a rename) can no longer overwrite each other.
- A CLI that is too old for chats now shows an **Update** button that runs its installer and checks the new version, instead of only an error.
- A reply you stopped is marked as stopped, not shown as an error.
- **Fork** no longer carries **Full access** over to the new chat; it starts at **Ask first**.
- A chat that switches account or loses its session keeps its context: the earlier conversation is passed to the new session, and a Claude session that can no longer be loaded is replaced and the message is sent again.
- `/skill` mentions inside code are ignored, and the five-Skill limit counts only Skills that are installed. A chat no longer lists other workspaces' project Skills.
- **Account default** uses the model that is actually the account's default.
- Closing a chat tab stops the provider from sending updates for it, and switching a chat's account stops commands the old session left running.
- Windows: the model list for Codex accounts loads.
- Claude: changing **Permissions** or **Plan** between replies applies to the next reply, and a reply Claude starts by itself (for example after a background task) is no longer cut off.
- `/` and `@` menus: typing with an input method (IME) no longer picks an item, the mouse selects only when it moves, and picking a file replaces the whole word and quotes paths with spaces.
- The model picker cannot be changed while a reply runs, and its radio groups work with the arrow keys.
- **Go back here**, **Fork** and rename can no longer run twice or during a reply; **Tasks** shows when a stop fails.
- File icons for names such as `.env.local`, `tsconfig.app.json`, `Dockerfile.dev` and `vite.config.ts`.
- Approval details and questions that are too long are cut with a visible note or refused, instead of growing without limit.
- Temporary files and sign-in terminals use Orkivo's data folder instead of `/tmp`.

## [0.4.2] - 2026-12-14

### Fixed
- Windows: **Check again** could not find Claude Code or Codex right after you installed them, because Orkivo looked only in the `PATH` it started with. It now also looks where their installers, WinGet and npm put them.
- Windows: terminals and agents in a workspace started in `C:\Windows` instead of the workspace folder, and a CLI installed as a `.cmd` file (npm) did not start.
- Windows: programs still running in a terminal kept running after you closed it.
- Windows: account folders written as `~/…` were not accepted, and SSH panes did not start in your user folder.
- **Start session** no longer overflows sideways when the folder path is long.

## [0.4.1] - 2026-12-13

### Added
- Chats: while a Claude reply waits, the progress line says whether Claude Code is still starting or is trying a failed request again. A reply that took 15 seconds or more to begin shows where the time went, and MCP servers that were not connected.

### Fixed
- Windows: **Open sign-in page** and **Copy sign-in link** never appeared during sign-in, because the terminal held back the link until Orkivo answered a question it ignored.
- Links in chat replies, onboarding and Databases did nothing when clicked; they now open in your default browser and bring it to the front. Web addresses written out in a reply are links too.

## [0.4.0] - 2026-12-13

### Added
- Chats: **MCP on / MCP off** under the message box turns the account's MCP servers off for a chat that does not need them, so its first reply starts sooner. They stay on by default.
- Notifications now also appear over other apps while Orkivo is not the active window, on Linux, Windows and macOS: a chat or agent that needs your approval or has finished, errors, and new releases. Click one to open the chat or session.

### Changed
- Notification sounds are louder and longer; they were easy to miss.
- Chats: Claude Code stays running between a chat's messages (up to five minutes), so MCP servers no longer delay every reply, only the first. Slow servers could hold up each message for seconds, up to about 30, most noticeably on Windows.

### Fixed
- Linux: notification sounds were silent because WebKitGTK cannot play audio files served from inside the app; they now play from an inlined copy.
- Windows: chats with a Claude Code installed through npm (`claude.cmd`) could run in `C:\Windows` instead of the chat's folder, because the folder was passed as `\\?\C:\…`, which cmd.exe refuses. Existing chats continue in a new session with a recap.
- Windows: Settings → MCP, Skills and Plugins could not find the default login's folder (it was looked up through `HOME`, which Windows does not set).

## [0.3.3] - 2026-12-11

### Fixed
- Linux AppImage: notification sounds also play on systems that use ALSA without PulseAudio or PipeWire; the AppImage now bundles GStreamer's ALSA plugin.

## [0.3.2] - 2026-12-11

### Fixed
- Linux AppImage: Orkivo froze and its window went blank when a chat or agent finished, because the notification sound crashed the web view (the AppImage carried no GStreamer). The AppImage now bundles GStreamer's audio plugins.

## [0.3.1] - 2026-12-11

### Added
- Settings → General → **Uninstall Orkivo…**: removes Orkivo the way it was installed and quits. Copies from the install scripts are deleted, the Windows installer's uninstaller is run, and `.deb` or MSI installs get instructions. Orkivo's own data is deleted only if you tick **Also delete Orkivo's data**; provider accounts are never touched.

### Fixed
- Windows: Chats failed with "cannot run claude: batch file arguments are invalid" when Claude Code was installed with npm (`claude.cmd`); the chart instructions passed to it are now a single line.
- Linux: Claude Code or Codex in a folder that is group-writable only by your own private group (the usual result of umask 002) was refused as "writable by others"; it is now accepted. Groups with other members are still refused.
- The same error clicked again no longer stacks identical toasts.

## [0.3.0] - 2026-12-10

### Added
- Settings → **MCP**: see the MCP servers each Claude Code and Codex account has, install a server (HTTP with headers, or a local command with environment variables) into one or more accounts after reviewing the commands, and remove one from an account.

### Changed
- Databases moved from the sidebar to a **Databases** tab in Settings.

### Fixed
- Removing a database connection asked for confirmation with a dialog that never appeared in the app, so nothing happened; it now uses Orkivo's own dialog.

## [0.2.2] - 2026-12-10

### Changed
- Settings → Accounts: **Add and sign in** creates the account and opens the provider's sign-in page right away; each account also has **Sign in**. Choosing an existing login folder moved under **Advanced**.
- A newer Orkivo release stays marked beside the version in the header (**Update vX**) after its notification is dismissed; clicking it shows the notification again.

### Fixed
- Windows: signing in from onboarding and Accounts opens the sign-in page in the browser (the CLI does not open it there); the sign-in panel also offers **Open sign-in page**. Only `https` links on the provider's sign-in sites are opened.
- Windows: Git, the provider CLIs and archive previews run without flashing a command prompt window while you navigate.

## [0.2.1] - 2026-12-10

### Fixed
- Chats: when the confirmed Claude Code or Codex CLI is gone or was replaced (for example an old version removed by the CLI's own updater), sending a message and the model menu show **Confirm … again** instead of only an error, and the message is not stored as a failed reply.

## [0.2.0] - 2026-12-09

### Added
- First-run onboarding: find Claude Code and Codex or install them with their official installers (macOS and Linux, after you see the command; Windows shows how to install by hand), sign in through the tool's own login, pick or add an account and open a first project.

### Changed
- Chats: the account and model pickers beside Send are one chip with a menu: accounts with Claude and Codex icons, then that account's models with the provider's description and a check on the current one. **Refresh model list** asks the CLI again without restarting Orkivo, and a failed list offers a custom model ID. In a running chat the menu says that switching the account starts a new conversation with a recap.

### Fixed
- macOS and Linux: Orkivo opened from the Dock or a desktop launcher now finds CLIs in `~/.local/bin`, Homebrew and Linuxbrew folders, for detection and for the sessions and chats it starts.
- macOS: Codex accounts list their models in the model pickers (the App Server `model/list` request now runs on macOS too); Codex usage refresh stays Linux-only.
- Codex model list and usage refresh work with Codex CLI 0.166 and later, which reject App Server requests without `params`.

## [0.1.1] - 2026-12-08

### Fixed
- macOS: provider CLIs installed with Homebrew on Apple Silicon (`/opt/homebrew/bin`) are no longer rejected as untrusted executables because their folder is writable by the `admin` group.

## [0.1.0] - 2026-12-07

### Added
- Chats: Claude may run shell commands after you allow each one, so it can read files it could not open directly (such as large PDFs). Without the approval helper Bash stays off.
- Chats: replies show Markdown tables, code blocks with their language and a Copy button, and horizontal rules, in old chats too.
- Simple and Developer modes, switched beside the theme button and remembered: Simple (the default) hides Spaces, the Agents list and the terminal button in Workspaces, and its agent button there starts a chat in that folder. All borders are 1px.
- Chats: the sidebar shows how many chat tabs are open; in Simple mode it lists the chats that are replying; a toast and a sound tell you when a reply finishes while you are elsewhere; an opened chat scrolls to its latest message.
- Databases: edit which accounts can use a connection (add or remove accounts) without entering its connection string again, after reviewing the commands.
- Chats: replies can show charts (bar, line, pie, doughnut, radar, scatter and more) drawn with Chart.js from a ```chart JSON block, in Orkivo colours; Claude is told it can use them.
- Chats: a toast and a sound tell you when a chat waits for Allow / Deny while you are elsewhere. Claude is told to draw charts as ```chart blocks instead of ASCII bars, and text after a tool call no longer runs into the text before it.
- Chats: images in a reply show inline, and pages, images and PDFs it names open in a sandboxed preview from the chat folder. Charts fill their card.
- Overview usage: Claude limits reported during a chat (5-hour and 7-day) update the named account's usage, merged with the window not reported. Opening a chat from a notification scrolls to its latest message, also after images and charts load.
- Model pickers list the models each Claude login actually offers, read from Claude Code (the initialize request the Agent SDK uses, no prompt sent), instead of fixed aliases. Chats have the model picker beside Send, also in a running chat.
- New chats need a folder (files the AI creates are saved there): it starts as your Documents folder and can be changed; Send stays disabled without one.
- Chats: questions from Claude (AskUserQuestion) show as options you pick or answer in your own words, then Submit, like the Claude CLI. A Project memory button edits the folder's CLAUDE.md / AGENTS.md, shared by every chat in that folder. Shorter account ("Claude - gin") and model labels and narrower pickers on the New chat page.
- Chats: switch the account or provider of a running chat next to the model; the conversation continues there with a recap of the chat.
- Clicking a chat or agent notification opens that chat or session. Agent notifications appear only in Developer mode. The chat progress buddy is a random pixel critter (buddy, T-rex, bird, running cat or hopping frog) in a random Orkivo colour.
- Dark mode uses neutral greys instead of purple-tinted backgrounds; the lavender brand colour stays.
- Spaces: terminal tabs on this computer and on SSH hosts, listed in the sidebar, with splits, resizable panes and right-click actions.
- Spaces: an Explorer style path bar shows the active shell's folder; click a parent folder, pick a folder from the `›` menus, or type a path to change to it.
- Agents: start Claude Code or Codex beside a shell, in the active terminal's current folder by default or in the workspace folder; the sidebar groups agents by Working, Asking and Idle and notifies when a turn finishes.
- Files and Changes drawers with a searchable list, a resizable file list, file-type icons, in-app previews for HTML (with its folder's assets), images and PDFs, archive listings (zip and tar.gz built in; 7z, rar and others through 7-Zip), Open with default app / Show in folder for office, audio and video files, right-click copy, paste, delete and new file or folder, and a VS Code style file and diff viewer that follow the selected pane's folder.
- Provider accounts with models listed by the provider, per-account usage limits on the Overview, and installed Plugins and Skills per account.
- Share Skills and plugins as `.zip` packages (export, review, import into several profiles) and an Update button for installed plugins.
- Chats page for everyday users: chat in tabs with a chosen Claude Code or Codex account, see what the AI did as plain steps, and continue chats later; attach files by drag and drop and allow or deny each change Claude wants to make.
- Databases page in the sidebar: give agents read-only access (no DML or DDL) to one or more databases through DBHub (MCP) in chosen accounts. Agents are told to explain each query with its plan and estimated time and to ask before queries over 10 seconds. Connections export and import as `.json` without passwords.
- Sidebar search (`Ctrl+K`) for pages, settings, agents, workspaces and hosts.
- Documentation site, security policy, contribution guide and third-party license notices.

### Removed
- The Anthropic API key chat and its settings; Chats uses your provider accounts instead (ADR 0020). Its old conversations are removed from the database and a saved API key is removed from the system password store.

## [0.0.1] - 2026-12-05

### Added
- First developer preview: workspaces, provider detection and terminal sessions on Linux.
