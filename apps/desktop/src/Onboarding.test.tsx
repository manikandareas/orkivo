import { afterEach, expect, test, vi } from "vitest";
import { cleanup, render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { clearMocks, mockIPC } from "@tauri-apps/api/mocks";
import { Onboarding } from "./Onboarding";

const caps = { ptyLaunch: "supported", structuredChat: "unknown", resume: "unknown", usage: "unknown", multipleProfiles: "unknown" };
const missing = (kind: string) => ({ kind, detection: { status: "missing" }, capabilities: caps, defaultHome: null });
const found = (kind: string, defaultHome: string | null = null) => ({
  kind, detection: { status: "found", path: `/home/u/.local/bin/${kind}`, version: "1.0.0" }, capabilities: caps, defaultHome,
});
const profile = (kind: string) => ({ id: `p-${kind}`, providerKind: kind, label: kind, executablePath: `/bin/${kind}`, createdAt: "", updatedAt: "" });
const workspace = { id: "w1", name: "my-app", rootPath: "/home/u/my-app", category: null, createdAt: "", updatedAt: "" };

let calls: { cmd: string; args: unknown }[] = [];
function setup(providers: unknown[], overrides: Record<string, (args: Record<string, unknown>) => unknown> = {}) {
  calls = [];
  mockIPC((cmd, args) => {
    calls.push({ cmd, args });
    const a = args as Record<string, unknown>;
    if (overrides[cmd]) return overrides[cmd](a);
    switch (cmd) {
      case "list_providers": return providers;
      case "list_connection_profiles": return [];
      case "list_accounts": return [];
      case "confirm_executable": return profile(a.kind as string);
      case "pick_folder": return "/home/u/my-app";
      case "list_workspaces": return [];
      case "create_workspace": return workspace;
      case "add_account": return { id: "a1", providerKind: a.provider, name: a.name, configDir: "/data/a1", model: null, isDefault: true };
      default: return null;
    }
  });
}

afterEach(() => {
  cleanup();
  clearMocks();
});

test("confirms an installed tool, keeps the existing login and opens the project", async () => {
  setup([found("claudeCode", "/home/u/.claude"), missing("codex")]);
  const onDone = vi.fn();
  const user = userEvent.setup();
  render(<Onboarding onDone={onDone} onError={() => {}} />);

  await user.click(await screen.findByRole("checkbox", { name: /Claude Code/ }));
  await waitFor(() => expect(calls).toContainEqual({ cmd: "confirm_executable", args: { kind: "claudeCode" } }));
  await user.click(screen.getByRole("button", { name: "Continue" }));

  expect(await screen.findByRole("radio", { name: /Keep my existing login/ })).toHaveAttribute("aria-checked", "true");
  await user.click(screen.getByRole("button", { name: "Continue" }));

  await user.click(await screen.findByRole("button", { name: /Choose a folder/ }));
  expect(await screen.findByText(/will open in/)).toHaveTextContent("Claude Code will open in my-app.");
  await user.click(screen.getByRole("button", { name: "Continue" }));
  await user.click(await screen.findByRole("button", { name: /Open my project/ }));

  expect(calls).toContainEqual({ cmd: "create_workspace", args: { input: { name: "my-app", rootPath: "/home/u/my-app", category: null } } });
  expect(calls.some((c) => c.cmd === "add_account")).toBe(false);
  expect(onDone).toHaveBeenCalledWith(expect.objectContaining({
    workspace,
    selection: expect.objectContaining({ providerKind: "claudeCode", choices: expect.objectContaining({ profileId: "p-claudeCode" }) }),
  }));
});

test("the existing Codex login says whether Codex reports it signed in", async () => {
  setup([missing("claudeCode"), found("codex", "/home/u/.codex")], {
    account_status: (a) => (a.accountId === null ? { signedIn: false, kind: null, plan: null } : null),
  });
  const user = userEvent.setup();
  render(<Onboarding onDone={() => {}} onError={() => {}} />);
  await user.click(await screen.findByRole("checkbox", { name: /Codex/ }));
  await waitFor(() => expect(calls).toContainEqual({ cmd: "confirm_executable", args: { kind: "codex" } }));
  await user.click(screen.getByRole("button", { name: "Continue" }));
  expect(await screen.findByRole("radio", { name: /Keep my existing login/ })).toHaveTextContent("Not signed in yet");
  expect(calls).toContainEqual({ cmd: "account_status", args: { accountId: null } });
});

test("installs a missing tool only after the user sees the command, then signs in", async () => {
  setup([missing("claudeCode"), missing("codex")], { install_provider: () => found("claudeCode") });
  const user = userEvent.setup();
  render(<Onboarding onDone={() => {}} onError={() => {}} />);

  const [installClaude] = await screen.findAllByRole("button", { name: "Install" });
  await user.click(installClaude);
  expect(screen.getByText("curl -fsSL https://claude.ai/install.sh | bash")).toBeInTheDocument();
  expect(calls.some((c) => c.cmd === "install_provider")).toBe(false);
  await user.click(screen.getByRole("button", { name: "Install now" }));
  await waitFor(() => expect(calls).toContainEqual(expect.objectContaining({ cmd: "install_provider", args: expect.objectContaining({ kind: "claudeCode" }) })));
  await waitFor(() => expect(calls).toContainEqual({ cmd: "confirm_executable", args: { kind: "claudeCode" } }));

  await user.click(await screen.findByRole("button", { name: "Sign in" }));
  await waitFor(() => expect(calls).toContainEqual(expect.objectContaining({ cmd: "provider_login", args: expect.objectContaining({ kind: "claudeCode" }) })));
  expect(await screen.findByRole("checkbox", { name: /Claude Code.*Signed in/ })).toHaveAttribute("aria-checked", "true");

  // Step 2 always shows; the login made during setup is preselected.
  await user.click(screen.getByRole("button", { name: "Continue" }));
  expect(await screen.findByRole("radio", { name: /Keep the login you just set up/ })).toHaveAttribute("aria-checked", "true");
  await user.click(screen.getByRole("button", { name: "Continue" }));
  expect(await screen.findByRole("button", { name: /Choose a folder/ })).toBeInTheDocument();
  expect(calls.some((c) => c.cmd === "add_account" || c.cmd === "set_default_account")).toBe(false);
});

test("existing accounts are listed and the picked one becomes the default", async () => {
  const account = (id: string, name: string, isDefault: boolean) =>
    ({ id, providerKind: "claudeCode", name, configDir: `/data/${name}`, model: null, isDefault });
  setup([found("claudeCode", "/home/u/.claude"), missing("codex")], {
    list_connection_profiles: () => [profile("claudeCode")],
    list_accounts: () => [account("a1", "work", true), account("a2", "personal", false)],
  });
  const user = userEvent.setup();
  render(<Onboarding onDone={() => {}} onError={() => {}} />);
  // Already confirmed: selected from the start, so step 2 follows right away.
  await waitFor(() => expect(screen.getByRole("button", { name: "Continue" })).toBeEnabled());
  await user.click(screen.getByRole("button", { name: "Continue" }));

  expect(await screen.findByRole("radio", { name: /work.*Current/ })).toHaveAttribute("aria-checked", "true");
  // With Orkivo accounts, the provider's own login is not offered separately.
  expect(screen.queryByRole("radio", { name: /Keep my existing login/ })).toBeNull();
  await user.click(screen.getByRole("radio", { name: /^personal/ }));
  await user.click(screen.getByRole("button", { name: "Continue" }));
  await waitFor(() => expect(calls).toContainEqual({ cmd: "set_default_account", args: { id: "a2" } }));
  expect(await screen.findByRole("button", { name: /Choose a folder/ })).toBeInTheDocument();
});

test("a failed install reports the reason as a toast and keeps the command to run by hand", async () => {
  setup([missing("claudeCode"), missing("codex")], {
    install_provider: () => { throw { code: "IO", message: "curl: (6) Could not resolve host: claude.ai" }; },
  });
  const onError = vi.fn();
  const user = userEvent.setup();
  render(<Onboarding onDone={() => {}} onError={onError} />);
  await user.click((await screen.findAllByRole("button", { name: "Install" }))[0]);
  await user.click(screen.getByRole("button", { name: "Install now" }));
  await waitFor(() => expect(onError).toHaveBeenCalledWith("Claude Code install didn't finish", "curl: (6) Could not resolve host: claude.ai"));
  expect(screen.queryByText("curl: (6) Could not resolve host: claude.ai")).toBeNull();
  expect(screen.getByRole("button", { name: /Copy command/ })).toBeInTheDocument();
  expect(screen.getByRole("button", { name: "Continue" })).toBeDisabled();
});

test("a new account needs a valid name; without signing in it is added on Continue", async () => {
  setup([found("claudeCode"), missing("codex")]);
  const user = userEvent.setup();
  render(<Onboarding onDone={() => {}} onError={() => {}} />);
  await user.click(await screen.findByRole("checkbox", { name: /Claude Code/ }));
  await waitFor(() => expect(screen.getByRole("button", { name: "Continue" })).toBeEnabled());
  await user.click(screen.getByRole("button", { name: "Continue" }));

  // No login folder on this computer yet: adding an account is preselected and needs a name.
  expect(await screen.findByRole("radio", { name: /Add an account/ })).toHaveAttribute("aria-checked", "true");
  expect(screen.getByRole("button", { name: "Continue" })).toBeDisabled();
  expect(screen.getByRole("button", { name: "Sign in" })).toBeDisabled();
  await user.type(screen.getByLabelText("Account name"), "my work");
  expect(screen.getByText(/Use letters, numbers/)).toBeInTheDocument();
  await user.clear(screen.getByLabelText("Account name"));
  await user.click(screen.getByRole("button", { name: "work" }));
  await user.click(screen.getByRole("button", { name: "Continue" }));
  await waitFor(() => expect(calls).toContainEqual({ cmd: "add_account", args: { provider: "claudeCode", name: "work", configDir: null } }));
  expect(await screen.findByRole("button", { name: /Choose a folder/ })).toBeInTheDocument();
});

test("adding another account signs in to that account right away", async () => {
  setup([found("claudeCode", "/home/u/.claude"), missing("codex")], {
    list_connection_profiles: () => [profile("claudeCode")],
    list_accounts: () => [{ id: "a1", providerKind: "claudeCode", name: "work", configDir: "/data/work", model: null, isDefault: true }],
    add_account: (a) => ({ id: "a2", providerKind: a.provider, name: a.name, configDir: "/data/personal", model: null, isDefault: false }),
  });
  const user = userEvent.setup();
  render(<Onboarding onDone={() => {}} onError={() => {}} />);
  await waitFor(() => expect(screen.getByRole("button", { name: "Continue" })).toBeEnabled());
  await user.click(screen.getByRole("button", { name: "Continue" }));

  await user.click(await screen.findByRole("radio", { name: /Add another account/ }));
  await user.click(screen.getByRole("button", { name: "personal" }));
  await user.click(screen.getByRole("button", { name: "Sign in" }));
  await waitFor(() => expect(calls).toContainEqual(expect.objectContaining({ cmd: "provider_login", args: expect.objectContaining({ kind: "claudeCode", accountId: "a2" }) })));
  expect(await screen.findByText(/is signed in and ready/)).toBeInTheDocument();
  expect(screen.queryByText(/Waiting for you to approve/)).toBeNull();

  await user.click(screen.getByRole("button", { name: "Continue" }));
  await waitFor(() => expect(calls).toContainEqual({ cmd: "set_default_account", args: { id: "a2" } }));
  expect(calls.filter((c) => c.cmd === "add_account")).toHaveLength(1);
});

test("an install can be cancelled without showing an error", async () => {
  let fail: (e: unknown) => void = () => {};
  setup([missing("claudeCode"), missing("codex")], {
    install_provider: () => new Promise((_, reject) => { fail = reject; }),
    setup_cancel: () => { fail({ code: "IO", message: "install failed" }); return null; },
  });
  const onError = vi.fn();
  const user = userEvent.setup();
  render(<Onboarding onDone={() => {}} onError={onError} />);
  await user.click((await screen.findAllByRole("button", { name: "Install" }))[0]);
  await user.click(screen.getByRole("button", { name: "Install now" }));
  await user.click(await screen.findByRole("button", { name: "Cancel" }));
  await waitFor(() => expect(calls).toContainEqual({ cmd: "setup_cancel", args: { kind: "claudeCode" } }));
  expect(await screen.findAllByRole("button", { name: "Install" })).toHaveLength(2);
  expect(onError).not.toHaveBeenCalled();
});

test("a new account says it is waiting for the browser until the sign-in finishes", async () => {
  let finish: () => void = () => {};
  setup([found("claudeCode", "/home/u/.claude"), missing("codex")], {
    list_connection_profiles: () => [profile("claudeCode")],
    list_accounts: () => [{ id: "a1", providerKind: "claudeCode", name: "work", configDir: "/data/work", model: null, isDefault: true }],
    add_account: (a) => ({ id: "a2", providerKind: a.provider, name: a.name, configDir: "/data/personal", model: null, isDefault: false }),
    provider_login: () => new Promise<null>((resolve) => { finish = () => resolve(null); }),
  });
  const user = userEvent.setup();
  render(<Onboarding onDone={() => {}} onError={() => {}} />);
  await waitFor(() => expect(screen.getByRole("button", { name: "Continue" })).toBeEnabled());
  await user.click(screen.getByRole("button", { name: "Continue" }));
  await user.click(await screen.findByRole("radio", { name: /Add another account/ }));
  await user.click(screen.getByRole("button", { name: "personal" }));
  await user.click(screen.getByRole("button", { name: "Sign in" }));
  expect(await screen.findByText(/Waiting for you to approve in your browser/)).toBeInTheDocument();
  expect(screen.queryByText(/signed in and ready/)).toBeNull();
  finish();
  expect(await screen.findByText(/is signed in and ready/)).toBeInTheDocument();
});
