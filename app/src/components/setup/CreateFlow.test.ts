// SPDX-FileCopyrightText: 2026 Zexin Yuan <gpm@yzx9.xyz>
//
// SPDX-License-Identifier: MIT OR Apache-2.0

import { invoke } from "@tauri-apps/api/core";
import { flushPromises, mount } from "@vue/test-utils";
import { beforeEach, describe, expect, it, vi } from "vitest";
import CreateFlow from "./CreateFlow.vue";

vi.mock("@tauri-apps/api/core");

/// Branch `invoke` by command name. `done`-emission + call ordering are the
/// things under test, so a per-command map is more robust than a value queue.
function mockInvoke(handlers: Record<string, (args?: Record<string, unknown>) => unknown>) {
  vi.mocked(invoke).mockImplementation(async (cmd: string, args?: unknown) => {
    const h = handlers[cmd];
    if (h) return h(args as Record<string, unknown> | undefined);
    // The setup flow resolves the active repo id (for the first push) from the
    // persisted registry; default to a registered repo so resolveActiveRepoId
    // succeeds without each push test restating it.
    if (cmd === "get_app_config") return { repositories: ["test-repo"], last_active: "test-repo" };
    return undefined;
  });
}

/// The whole point of the backend-held refactor: the generated secret identity
/// must never appear in any IPC payload. Scans every recorded `invoke` call —
/// both for a secret-looking string AND for any command receiving an `identity`
/// field (the structural regression this refactor removed).
function expectNoSecretCrossedIPC() {
  for (const [cmd, args] of vi.mocked(invoke).mock.calls) {
    if (args && typeof args === "object" && "identity" in (args as Record<string, unknown>)) {
      throw new Error(
        `${cmd} was invoked with an \`identity\` field — the secret must stay backend-side`,
      );
    }
  }
  const dump = JSON.stringify(vi.mocked(invoke).mock.calls);
  expect(dump).not.toContain("AGE-SECRET-KEY");
  expect(dump).not.toContain("BEGIN OPENSSH PRIVATE KEY");
}

describe("CreateFlow", () => {
  beforeEach(() => {
    vi.clearAllMocks();
  });

  async function clickButton(wrapper: ReturnType<typeof mount>, text: string) {
    const btn = wrapper.findAll("button").find((b) => b.text().includes(text));
    if (!btn) throw new Error(`button "${text}" not found`);
    await btn.trigger("click");
    await flushPromises();
  }

  async function submit(wrapper: ReturnType<typeof mount>) {
    await wrapper.find("form").trigger("submit.prevent");
    await flushPromises();
  }

  /// BaseSegmentedControl renders sr-only radios (not buttons), keyed by the
  /// `name` prop. Trigger `change` to select.
  async function selectKind(wrapper: ReturnType<typeof mount>, kind: "age" | "pq" | "ssh") {
    const radios = wrapper.findAll('input[name="create-identity-kind"]');
    const index = { age: 0, pq: 1, ssh: 2 }[kind];
    await radios[index]!.trigger("change");
    await flushPromises();
  }

  it("creates a hybrid age store with the full recipient, displaying only a preview", async () => {
    const recipient = `age1pq1${"q".repeat(1950)}`;
    mockInvoke({ generate_identity: () => recipient });
    const wrapper = mount(CreateFlow);
    await selectKind(wrapper, "pq");
    expect(wrapper.text()).toContain("ML-KEM-768");
    await clickButton(wrapper, "Generate identity");
    expect(invoke).toHaveBeenCalledWith("generate_identity", { kind: "pq", passphrase: null });
    expect(wrapper.text()).not.toContain(recipient);
    await submit(wrapper);
    expect(invoke).toHaveBeenCalledWith("create_store", expect.objectContaining({ recipient }));
    expectNoSecretCrossedIPC();
  });

  // ── age identity path ──────────────────────────────────────────────────

  it("generates an age identity (recipient only) and creates a local-only store", async () => {
    mockInvoke({
      generate_identity: (args) => {
        expect(args).toEqual({ kind: "age", passphrase: null });
        return "age1recipientkey";
      },
      create_store: (args) => {
        expect(args).toEqual({
          recipient: "age1recipientkey",
          repoUrl: null,
          pat: null,
          sshKey: null,
          sshPassphrase: null,
        });
        return undefined;
      },
      complete_setup_from_file: (args) => {
        // No `identity` field — the secret is consumed from backend state.
        expect(args).toEqual({ passphrase: null });
        return undefined;
      },
    });

    const wrapper = mount(CreateFlow);
    await flushPromises();

    // No recipient yet — the panel is absent.
    expect(wrapper.text()).not.toContain("Recipient");

    await clickButton(wrapper, "Generate identity");
    expect(invoke).toHaveBeenCalledWith("generate_identity", {
      kind: "age",
      passphrase: null,
    });
    expect(wrapper.text()).toContain("age1recipientkey");

    await submit(wrapper);

    expect(invoke).toHaveBeenCalledWith("create_store", expect.anything());
    expect(invoke).toHaveBeenCalledWith("complete_setup_from_file", expect.anything());
    // No remote → no first push.
    expect(invoke).not.toHaveBeenCalledWith("push_repo");
    expect(wrapper.emitted("done")).toHaveLength(1);

    // The invariant: the generated secret never crosses IPC.
    expectNoSecretCrossedIPC();
  });

  it("age seal passphrase is snapshotted before the create awaits (survives a mid-create back-wipe)", async () => {
    // A browser-back during the create_store await fires useWipeOnLeave, which
    // wipes the live passphrase ref. complete_setup_from_file must read the
    // snapshot taken at onCreate start, not the now-empty live field — else the
    // identity saves unencrypted despite the user typing a seal passphrase.
    let resolveCreate!: () => void;
    mockInvoke({
      generate_identity: () => "age1recipientkey",
      is_configured: () => false,
      create_store: () =>
        new Promise<void>((r) => {
          resolveCreate = r;
        }),
      complete_setup_from_file: () => undefined,
    });

    const wrapper = mount(CreateFlow);
    await flushPromises();
    await clickButton(wrapper, "Generate identity");

    // Type a seal passphrase + matching confirm + ack so Create is enabled.
    await wrapper.find("#create-passphrase").setValue("seal-secret");
    await wrapper.find("#create-passphrase-confirm").setValue("seal-secret");
    await wrapper.find('input[type="checkbox"]').setValue(true);

    await wrapper.find("form").trigger("submit.prevent");
    await flushPromises(); // onCreate: snapshot taken, is_configured + create_store pending

    // Browser-back during the create wipes the live field.
    window.dispatchEvent(new PopStateEvent("popstate"));
    await flushPromises();
    expect((wrapper.find("#create-passphrase").element as HTMLInputElement).value).toBe("");

    // create_store resolves → complete_setup_from_file runs with the snapshot.
    resolveCreate();
    await flushPromises();

    expect(invoke).toHaveBeenCalledWith("complete_setup_from_file", {
      passphrase: "seal-secret",
    });
  });

  it("renders the public recipient but never holds a secret", async () => {
    mockInvoke({
      generate_identity: () => "age1pub",
    });
    const wrapper = mount(CreateFlow);
    await flushPromises();
    await clickButton(wrapper, "Generate identity");

    expect(wrapper.text()).toContain("age1pub");
    // No secret identity string exists anywhere in the rendered output.
    expect(wrapper.text()).not.toContain("AGE-SECRET-KEY");
    expectNoSecretCrossedIPC();
  });

  // ── SSH identity path ──────────────────────────────────────────────────

  it("generates an SSH identity (recipient only) and seeds it as the recipient", async () => {
    mockInvoke({
      generate_identity: (args) => {
        expect(args).toEqual({ kind: "ssh", passphrase: null });
        return "ssh-ed25519 AAAApub";
      },
      create_store: (args) => {
        expect(args).toMatchObject({
          recipient: "ssh-ed25519 AAAApub",
          repoUrl: null,
        });
        return undefined;
      },
      complete_setup_from_file: (args) => {
        expect(args).toEqual({ passphrase: null });
        return undefined;
      },
    });

    const wrapper = mount(CreateFlow);
    await flushPromises();

    await selectKind(wrapper, "ssh");
    // Switching kind cleared any prior identity — no recipient yet.
    expect(wrapper.text()).not.toContain("ssh-ed25519");
    await clickButton(wrapper, "Generate SSH key");
    expect(wrapper.text()).toContain("ssh-ed25519 AAAApub");

    await submit(wrapper);

    expect(wrapper.emitted("done")).toHaveLength(1);
    // The SSH private key never crosses IPC.
    expectNoSecretCrossedIPC();
  });

  // ── remote paths ───────────────────────────────────────────────────────

  it("creates + pushes when an HTTPS remote is given", async () => {
    const calls: string[] = [];
    mockInvoke({
      generate_identity: () => "age1r",
      create_store: () => {
        calls.push("create_store");
        return undefined;
      },
      complete_setup_from_file: () => {
        calls.push("complete_setup_from_file");
        return undefined;
      },
      push_repo: () => {
        calls.push("push_repo");
        return undefined;
      },
    });

    const wrapper = mount(CreateFlow);
    await flushPromises();
    await clickButton(wrapper, "Generate identity");
    await wrapper.find('input[id="repo-url"]').setValue("https://example.com/r.git");
    await wrapper.find('input[id="pat"]').setValue("my-pat");
    await submit(wrapper);

    // create → complete_setup_from_file → push_repo, in that order (deferred push).
    expect(calls).toEqual(["create_store", "complete_setup_from_file", "push_repo"]);
    expect(invoke).toHaveBeenCalledWith("create_store", {
      recipient: "age1r",
      repoUrl: "https://example.com/r.git",
      pat: "my-pat",
      sshKey: null,
      sshPassphrase: null,
    });
    expect(wrapper.emitted("done")).toHaveLength(1);
    expectNoSecretCrossedIPC();
  });

  it("sends SSH auth for an SSH remote URL (passphrase verbatim)", async () => {
    mockInvoke({
      generate_identity: () => "age1r",
      create_store: (args) => {
        expect(args).toEqual({
          recipient: "age1r",
          repoUrl: "git@github.com:user/repo.git",
          pat: null,
          sshKey: "push-auth-key",
          // An opaque secret crosses byte-verbatim — a trim would re-key a
          // credential whose real passphrase carries whitespace.
          sshPassphrase: " pw ",
        });
        return undefined;
      },
      complete_setup_from_file: () => undefined,
      push_repo: () => undefined,
    });

    const wrapper = mount(CreateFlow);
    await flushPromises();
    await clickButton(wrapper, "Generate identity");
    await wrapper.find('input[id="repo-url"]').setValue("git@github.com:user/repo.git");
    await wrapper.find('textarea[id="ssh-key"]').setValue("push-auth-key");
    await wrapper.find('input[id="ssh-passphrase"]').setValue(" pw ");
    await submit(wrapper);

    expect(invoke).toHaveBeenCalledWith("push_repo", {
      repoId: "test-repo",
    });
    expect(wrapper.emitted("done")).toHaveLength(1);
  });

  // ── validation ─────────────────────────────────────────────────────────

  it("leaves the URL field un-required so a local-only store can be created", async () => {
    // jsdom does not enforce HTML5 constraint validation, so a bare `required`
    // on the URL `<input>` passes every unit test yet blocks an empty-URL
    // submit in a real WebView. The create flow must opt out of it so a store
    // with no remote is creatable. Assert the rendered attribute directly.
    mockInvoke({ generate_identity: () => "age1r" });
    const wrapper = mount(CreateFlow);
    await flushPromises();
    expect(wrapper.find('input[id="repo-url"]').attributes("required")).toBeUndefined();
  });

  it("requires an identity before creating", async () => {
    const wrapper = mount(CreateFlow);
    await flushPromises();
    await submit(wrapper);

    expect(wrapper.find("[role='alert']").text()).toBe("Generate an identity first");
    expect(invoke).not.toHaveBeenCalledWith("create_store", expect.anything());
  });

  it("rejects authentication fields without a repository URL", async () => {
    mockInvoke({
      generate_identity: () => "age1r",
    });
    const wrapper = mount(CreateFlow);
    await flushPromises();
    await clickButton(wrapper, "Generate identity");
    // PAT entered but no URL.
    await wrapper.find('input[id="pat"]').setValue("stray-pat");
    await submit(wrapper);

    expect(wrapper.find("[role='alert']").text()).toContain("Enter a repository URL");
    expect(invoke).not.toHaveBeenCalledWith("create_store", expect.anything());
    expect(wrapper.emitted("done")).toBeUndefined();
  });

  it("rejects an SSH remote URL without a push-auth key", async () => {
    mockInvoke({
      generate_identity: () => "age1r",
    });
    const wrapper = mount(CreateFlow);
    await flushPromises();
    await clickButton(wrapper, "Generate identity");
    await wrapper.find('input[id="repo-url"]').setValue("git@github.com:user/repo.git");
    await submit(wrapper);

    expect(wrapper.find("[role='alert']").text()).toBe(
      "SSH private key is required for SSH remote URLs",
    );
  });

  it("surfaces a create_store failure without emitting done", async () => {
    mockInvoke({
      generate_identity: () => "age1r",
      create_store: () => {
        throw { code: "STORE_ERROR", message: "disk full" };
      },
    });
    const wrapper = mount(CreateFlow);
    await flushPromises();
    await clickButton(wrapper, "Generate identity");
    await submit(wrapper);

    expect(wrapper.find("[role='alert']").text()).toBe("disk full");
    expect(invoke).not.toHaveBeenCalledWith("complete_setup_from_file", expect.anything());
    expect(wrapper.emitted("done")).toBeUndefined();
  });

  it("surfaces a complete_setup_from_file failure without pushing or emitting done", async () => {
    // The store was created but the identity didn't persist — the orphan-
    // recipient concern. The first push must be skipped (identity not durable)
    // and the user must not be navigated to entries.
    mockInvoke({
      generate_identity: () => "age1r",
      create_store: () => undefined,
      complete_setup_from_file: () => {
        throw { code: "STORE_ERROR", message: "identity save failed" };
      },
    });
    const wrapper = mount(CreateFlow);
    await flushPromises();
    await clickButton(wrapper, "Generate identity");
    await wrapper.find('input[id="repo-url"]').setValue("https://example.com/r.git");
    await submit(wrapper);

    expect(wrapper.find("[role='alert']").text()).toBe("identity save failed");
    expect(invoke).toHaveBeenCalledWith("complete_setup_from_file", expect.anything());
    expect(invoke).not.toHaveBeenCalledWith("push_repo", expect.anything());
    expect(wrapper.emitted("done")).toBeUndefined();
  });

  // ── deferred-push atomicity ────────────────────────────────────────────

  it("blocks navigation when the first push fails (store is created locally)", async () => {
    mockInvoke({
      generate_identity: () => "age1r",
      create_store: () => undefined,
      complete_setup_from_file: () => undefined,
      push_repo: () => {
        throw { code: "NETWORK_ERROR", message: "remote unreachable" };
      },
    });

    const wrapper = mount(CreateFlow);
    await flushPromises();
    await clickButton(wrapper, "Generate identity");
    await wrapper.find('input[id="repo-url"]').setValue("https://example.com/r.git");
    await submit(wrapper);

    // create + complete_setup_from_file succeeded; the push failed → stay on
    // the page with a visible error so the user knows the store didn't sync.
    expect(invoke).toHaveBeenCalledWith("push_repo", {
      repoId: "test-repo",
    });
    expect(wrapper.find("[role='alert']").text()).toContain("remote unreachable");
    expect(wrapper.find("[role='alert']").text()).toContain("saved locally");
    expect(wrapper.emitted("done")).toBeUndefined();

    // The user can still leave with the local store, without another push.
    vi.mocked(invoke).mockClear();
    await clickButton(wrapper, "Cancel");
    expect(wrapper.emitted("done")).toHaveLength(1);
    expect(invoke).not.toHaveBeenCalled();
  });

  // ── clearing the staged identity ───────────────────────────────────────

  it("drops the staged identity when switching kind", async () => {
    mockInvoke({ generate_identity: () => "age1r" });
    const wrapper = mount(CreateFlow);
    await flushPromises();
    await clickButton(wrapper, "Generate identity");
    expect(wrapper.text()).toContain("age1r");

    // Switching to SSH must drop the staged age identity so it can't be saved
    // stale — the backend is told to forget it, and the recipient panel clears.
    await selectKind(wrapper, "ssh");
    expect(invoke).toHaveBeenCalledWith("clear_pending_identity");
    expect(wrapper.text()).not.toContain("age1r");
  });

  // ── SSH passphrase is fixed at mint time ───────────────────────────────

  it("locks the SSH passphrase field after generation and reuses the minted value", async () => {
    let completeArgs: Record<string, unknown> | undefined;
    mockInvoke({
      generate_identity: (args) => {
        expect(args).toEqual({ kind: "ssh", passphrase: "original-pass" });
        return "ssh-ed25519 AAAApub";
      },
      is_configured: () => false,
      create_store: () => undefined,
      complete_setup_from_file: (args) => {
        completeArgs = args;
        return undefined;
      },
    });

    const wrapper = mount(CreateFlow);
    await flushPromises();
    await selectKind(wrapper, "ssh");
    const passInput = wrapper.find('input[id="create-passphrase"]');
    // Editable before generation.
    expect(passInput.attributes("disabled")).toBeUndefined();
    await passInput.setValue("original-pass");
    await wrapper.find('input[id="create-passphrase-confirm"]').setValue("original-pass");
    await clickButton(wrapper, "Generate SSH key");

    // Locked after generation — for SSH the passphrase is fixed at mint time.
    expect(passInput.attributes("disabled")).toBeDefined();

    // Even if the live field diverges (a mid-generate keystroke before the lock
    // took effect, or a programmatic change), complete must reuse the value that
    // actually minted the key — SSH derives its recipient from the PEM it encrypted.
    await passInput.setValue("changed-pass");
    await submit(wrapper);

    expect(completeArgs).toEqual({ passphrase: "original-pass" });
  });

  it("rejects an SSH generate when the passphrase and confirm do not match", async () => {
    mockInvoke({ generate_identity: () => "ssh-ed25519 AAAApub" });

    const wrapper = mount(CreateFlow);
    await flushPromises();
    await selectKind(wrapper, "ssh");
    await wrapper.find('input[id="create-passphrase"]').setValue("secret");
    await wrapper.find('input[id="create-passphrase-confirm"]').setValue("different");
    await clickButton(wrapper, "Generate SSH key");

    // The passphrase is baked into the SSH key at mint time, so a mismatch must
    // block the mint entirely — the key must not be generated with a typo.
    expect(invoke).not.toHaveBeenCalledWith("generate_identity", expect.anything());
    expect(wrapper.text()).toContain("Passphrases do not match");
    expect(wrapper.text()).not.toContain("ssh-ed25519");
  });

  // ── retry after a non-fatal push failure ───────────────────────────────

  it("replaces setup with a push-only retry after the local store is saved", async () => {
    const push = vi
      .fn()
      .mockRejectedValueOnce({ message: "remote unreachable" })
      .mockRejectedValueOnce({ message: "still offline" })
      .mockResolvedValue(undefined);
    mockInvoke({
      generate_identity: () => "age1r",
      is_configured: () => false,
      push_repo: push,
    });

    const wrapper = mount(CreateFlow);
    await clickButton(wrapper, "Generate identity");
    await wrapper.get("#create-passphrase").setValue("seal-secret");
    await wrapper.get("#create-passphrase-confirm").setValue("seal-secret");
    await wrapper.get('input[type="checkbox"]').setValue(true);
    await wrapper.get("#repo-url").setValue("https://example.com/r.git");
    await wrapper.get("#pat").setValue("my-pat");
    await submit(wrapper);

    expect(invoke).toHaveBeenCalledWith("complete_setup_from_file", { passphrase: "seal-secret" });
    expect(wrapper.get('[role="alert"]').text()).toContain("remote unreachable");
    expect(wrapper.find("input, textarea").exists()).toBe(false);
    expect(wrapper.text()).not.toContain("Generate identity");
    expect(wrapper.get('button[type="submit"]').text()).toBe(
      wrapper.vm.$t("setup.create.retryPush"),
    );
    expect(wrapper.text()).toContain(wrapper.vm.$t("setup.create.retryPushHint"));

    vi.mocked(invoke).mockClear();
    await submit(wrapper);
    expect(wrapper.get('[role="alert"]').text()).toContain("still offline");
    expect(wrapper.find("input, textarea").exists()).toBe(false);
    expect(wrapper.emitted("done")).toBeUndefined();

    await submit(wrapper);
    expect(vi.mocked(invoke).mock.calls.map(([cmd]) => cmd)).toEqual([
      "get_app_config",
      "push_repo",
      "get_app_config",
      "push_repo",
    ]);
    expect(push).toHaveBeenLastCalledWith({ repoId: "test-repo" });
    expect(wrapper.emitted("done")).toHaveLength(1);
  });

  // ── unrecoverable passphrase ack ───────────────────────────────────────

  it("age: gates Create Store on the unrecoverable ack once a passphrase is typed", async () => {
    mockInvoke({
      generate_identity: () => "age1r",
      is_configured: () => false,
      create_store: () => undefined,
      complete_setup_from_file: () => undefined,
    });
    const wrapper = mount(CreateFlow);
    await flushPromises();
    await clickButton(wrapper, "Generate identity");

    // Type an seal passphrase → ack appears, unchecked → Create Store disabled.
    await wrapper.find('input[id="create-passphrase"]').setValue("secret");
    await wrapper.find('input[id="create-passphrase-confirm"]').setValue("secret");
    const ack = wrapper.find('input[type="checkbox"]');
    expect(ack.exists()).toBe(true);
    expect((ack.element as HTMLInputElement).checked).toBe(false);
    const createBtn = wrapper.findAll("button").find((b) => b.text().includes("Create Store"))!;
    expect((createBtn.element as HTMLButtonElement).disabled).toBe(true);

    // Enter-key backstop: submit is blocked via validate() too.
    await submit(wrapper);
    expect(invoke).not.toHaveBeenCalledWith("create_store", expect.anything());

    // Acknowledge → Create Store enables and the store is created.
    await ack.setValue(true);
    expect(
      (
        wrapper.findAll("button").find((b) => b.text().includes("Create Store"))!
          .element as HTMLButtonElement
      ).disabled,
    ).toBe(false);
    await submit(wrapper);
    expect(invoke).toHaveBeenCalledWith("complete_setup_from_file", {
      passphrase: "secret",
    });
    expect(wrapper.emitted("done")).toHaveLength(1);
  });

  it("age: editing the passphrase after acking forces a re-ack", async () => {
    mockInvoke({
      generate_identity: () => "age1r",
      is_configured: () => false,
    });
    const wrapper = mount(CreateFlow);
    await flushPromises();
    await clickButton(wrapper, "Generate identity");
    await wrapper.find('input[id="create-passphrase"]').setValue("secret");
    await wrapper.find('input[id="create-passphrase-confirm"]').setValue("secret");
    await wrapper.find('input[type="checkbox"]').setValue(true);

    // Editing the passphrase invalidates the ack → Create Store re-gated.
    await wrapper.find('input[id="create-passphrase"]').setValue("changed");
    await wrapper.find('input[id="create-passphrase-confirm"]').setValue("changed");
    expect((wrapper.find('input[type="checkbox"]').element as HTMLInputElement).checked).toBe(
      false,
    );
    const createBtn = wrapper.findAll("button").find((b) => b.text().includes("Create Store"))!;
    expect((createBtn.element as HTMLButtonElement).disabled).toBe(true);
    await submit(wrapper);
    expect(invoke).not.toHaveBeenCalledWith("complete_setup_from_file", expect.anything());
  });

  it("ssh: shows no unrecoverable ack and Generate SSH key is not gated", async () => {
    mockInvoke({ generate_identity: () => "ssh-ed25519 AAAApub" });
    const wrapper = mount(CreateFlow);
    await flushPromises();
    await selectKind(wrapper, "ssh");
    // SSH key-gen uses SSH's own native passphrase protection → no ack.
    await wrapper.find('input[id="create-passphrase"]').setValue("ssh-pass");
    await wrapper.find('input[id="create-passphrase-confirm"]').setValue("ssh-pass");
    expect(wrapper.find('input[type="checkbox"]').exists()).toBe(false);
    expect(wrapper.text()).not.toContain("cannot be recovered");

    // Generate SSH key works without any ack.
    await clickButton(wrapper, "Generate SSH key");
    expect(invoke).toHaveBeenCalledWith("generate_identity", {
      kind: "ssh",
      passphrase: "ssh-pass",
    });
  });

  it("switching age→ssh clears the age ack so it can't leak across kinds", async () => {
    mockInvoke({
      generate_identity: () => "age1r",
      clear_pending_identity: () => undefined,
    });
    const wrapper = mount(CreateFlow);
    await flushPromises();
    await wrapper.find('input[id="create-passphrase"]').setValue("secret");
    await wrapper.find('input[id="create-passphrase-confirm"]').setValue("secret");
    const ack = wrapper.find('input[type="checkbox"]');
    await ack.setValue(true);
    expect((ack.element as HTMLInputElement).checked).toBe(true);

    // Switch to SSH then back to age — the ack must have reset to unchecked.
    await selectKind(wrapper, "ssh");
    await selectKind(wrapper, "age");
    await wrapper.find('input[id="create-passphrase"]').setValue("secret");
    await wrapper.find('input[id="create-passphrase-confirm"]').setValue("secret");
    expect((wrapper.find('input[type="checkbox"]').element as HTMLInputElement).checked).toBe(
      false,
    );
  });

  it("age: empty (plaintext) passphrase shows no ack and Create Store is enabled", async () => {
    mockInvoke({ generate_identity: () => "age1r" });
    const wrapper = mount(CreateFlow);
    await flushPromises();
    await clickButton(wrapper, "Generate identity");
    // No passphrase typed → plaintext → no lockout risk → no ack.
    expect(wrapper.find('input[type="checkbox"]').exists()).toBe(false);
    expect(wrapper.text()).not.toContain("cannot be recovered");
    const createBtn = wrapper.findAll("button").find((b) => b.text().includes("Create Store"))!;
    expect((createBtn.element as HTMLButtonElement).disabled).toBe(false);
  });
});
