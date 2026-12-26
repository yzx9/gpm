// SPDX-FileCopyrightText: 2026 Zexin Yuan <gpm@yzx9.xyz>
//
// SPDX-License-Identifier: MIT OR Apache-2.0

import { type RuntimePlatform } from "@/api";
import {
  BACK_HANDLER_KEY,
  createBackHandlerRegistry,
  createPlatform,
  createScrollLockController,
  createSecureScreen,
  createToast,
  PLATFORM_KEY,
  SCROLL_LOCK_KEY,
  SECURE_SCREEN_KEY,
  TOAST_KEY,
} from "@/composables";
import { invoke } from "@tauri-apps/api/core";
import { flushPromises, mount } from "@vue/test-utils";
import { beforeEach, describe, expect, it, vi } from "vitest";
import SetupPage from "./SetupPage.vue";

const { mockPush, mockReplace } = vi.hoisted(() => ({
  mockPush: vi.fn(),
  mockReplace: vi.fn(),
}));

vi.mock("@tauri-apps/api/core");
vi.mock("vue-router", () => ({
  createRouter: vi.fn(),
  createWebHashHistory: vi.fn(),
  useRouter: () => ({
    push: mockPush,
    replace: mockReplace,
    back: vi.fn(),
  }),
  useRoute: () => ({
    params: {},
    query: {},
    name: "",
    path: "/",
    fullPath: "/",
  }),
}));

describe("SetupPage", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    // Default: repo not ready (fresh setup)
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === "is_repo_ready") return false;
      return undefined;
    });
  });

  // ── Step 1: Clone ──────────────────────────────────────────────────────

  // RepoCloneForm uses the toast queue (main.ts provides TOAST_KEY app-wide);
  // mount through this so every test has it without repeating the provider.
  // SetupPage also holds a screen-capture claim (R031); provide a DESKTOP
  // secure-screen (available:false) so the claim is a no-op here and its
  // set_secure IPC doesn't disturb these tests' invoke mock queues. The claim's
  // real IPC behavior is covered in useSecureScreen / useSecureClaim tests.
  function mountPage(available = false, platform: RuntimePlatform = "linux") {
    return mount(SetupPage, {
      global: {
        provide: {
          [TOAST_KEY]: createToast(),
          [SECURE_SCREEN_KEY]: createSecureScreen({ available }),
          [PLATFORM_KEY]: createPlatform({ platform }),
          [BACK_HANDLER_KEY]: createBackHandlerRegistry(),
          [SCROLL_LOCK_KEY]: createScrollLockController(),
        },
      },
    });
  }

  async function fillStep1(
    wrapper: ReturnType<typeof mount>,
    opts: {
      repoUrl?: string;
      pat?: string;
      sshKey?: string;
      sshPassphrase?: string;
    } = {},
  ) {
    const defaults = {
      repoUrl: "https://github.com/user/passwords.git",
      pat: "",
    };
    const vals = { ...defaults, ...opts };

    if (vals.repoUrl !== undefined) {
      await wrapper.find('input[id="repo-url"]').setValue(vals.repoUrl);
    }
    if (vals.pat !== undefined) {
      const patEl = wrapper.find('input[id="pat"]');
      if (patEl.exists()) {
        await patEl.setValue(vals.pat);
      }
    }
    if (opts.sshKey !== undefined) {
      const sshKeyEl = wrapper.find('textarea[id="ssh-key"]');
      if (sshKeyEl.exists()) {
        await sshKeyEl.setValue(opts.sshKey);
      }
    }
    if (opts.sshPassphrase !== undefined) {
      const sshPassEl = wrapper.find('input[id="ssh-passphrase"]');
      if (sshPassEl.exists()) {
        await sshPassEl.setValue(opts.sshPassphrase);
      }
    }
  }

  async function submitStep1(wrapper: ReturnType<typeof mount>) {
    await wrapper.find("form").trigger("submit.prevent");
    await flushPromises();
  }

  describe("step 1 validation", () => {
    it("shows error when repo URL is empty", async () => {
      const wrapper = mountPage();
      await flushPromises();
      await fillStep1(wrapper, { repoUrl: "" });
      await submitStep1(wrapper);

      expect(wrapper.find("[role='alert']").text()).toBe("Repository URL is required");
      expect(invoke).not.toHaveBeenCalledWith("clone_repo", expect.anything());
    });

    it("shows error for non-HTTPS URL", async () => {
      const wrapper = mountPage();
      await flushPromises();
      await fillStep1(wrapper, {
        repoUrl: "http://github.com/user/repo.git",
      });
      await submitStep1(wrapper);

      expect(wrapper.find("[role='alert']").text()).toBe(
        "URL must be HTTPS or SSH format (e.g. git@host:user/repo.git)",
      );
    });
  });

  describe("step 1 clone", () => {
    it("calls clone_repo with correct args for HTTPS", async () => {
      vi.mocked(invoke)
        .mockImplementation(async (cmd: string) => {
          if (cmd === "is_repo_ready") return false;
          return undefined;
        })
        .mockResolvedValueOnce(false) // is_repo_ready
        .mockResolvedValueOnce(undefined); // clone_repo

      const wrapper = mountPage();
      await flushPromises();
      await fillStep1(wrapper, {
        repoUrl: "https://github.com/user/repo.git",
        pat: "my-token",
      });
      await submitStep1(wrapper);

      expect(invoke).toHaveBeenCalledWith("clone_repo", {
        repoUrl: "https://github.com/user/repo.git",
        pat: "my-token",
        sshKey: null,
        sshPassphrase: null,
      });
    });

    it("passes null for pat when empty", async () => {
      vi.mocked(invoke)
        .mockResolvedValueOnce(false) // is_repo_ready
        .mockResolvedValueOnce(undefined); // clone_repo

      const wrapper = mountPage();
      await flushPromises();
      await fillStep1(wrapper, { pat: "" });
      await submitStep1(wrapper);

      expect(invoke).toHaveBeenCalledWith("clone_repo", expect.objectContaining({ pat: null }));
    });

    it("advances to step 2 on success", async () => {
      vi.mocked(invoke)
        .mockResolvedValueOnce(false) // is_repo_ready
        .mockResolvedValueOnce(undefined); // clone_repo

      const wrapper = mountPage();
      await flushPromises();
      await fillStep1(wrapper);
      await submitStep1(wrapper);

      // Step 2 should be visible (identity field)
      expect(wrapper.find('textarea[id="identity"]').exists()).toBe(true);
    });

    it("saves a custom commit identity from Advanced during clone", async () => {
      const wrapper = mountPage();
      await flushPromises();
      await fillStep1(wrapper, { repoUrl: "https://github.com/user/repo.git" });
      await wrapper.find('input[id="su-commit-name"]').setValue("Alice");
      await wrapper.find('input[id="su-commit-email"]').setValue("alice@example.com");
      await submitStep1(wrapper);

      expect(invoke).toHaveBeenCalledWith("set_commit_identity", {
        name: "Alice",
        email: "alice@example.com",
      });
    });

    it("does not save a commit identity when Advanced is left blank", async () => {
      const wrapper = mountPage();
      await flushPromises();
      await fillStep1(wrapper, { repoUrl: "https://github.com/user/repo.git" });
      await submitStep1(wrapper);

      expect(invoke).not.toHaveBeenCalledWith("set_commit_identity", expect.anything());
    });

    it("displays error from clone failure", async () => {
      vi.mocked(invoke)
        .mockResolvedValueOnce(false) // is_repo_ready
        .mockRejectedValueOnce({
          code: "CloneFailed",
          message: "Clone failed",
        });

      const wrapper = mountPage();
      await flushPromises();
      await fillStep1(wrapper);
      await submitStep1(wrapper);

      expect(wrapper.find("[role='alert']").text()).toBe("Clone failed");
    });
  });

  // ── Step 2: Identity ───────────────────────────────────────────────────

  describe("step 2 identity", () => {
    async function mountAtStep2(
      recipientsList: RecipientInfo[] = [],
      available = false,
      platform: RuntimePlatform = "linux",
    ) {
      vi.mocked(invoke)
        .mockResolvedValueOnce(true) // is_repo_ready
        .mockResolvedValueOnce(recipientsList); // list_recipients

      const wrapper = mountPage(available, platform);
      await flushPromises();
      return wrapper;
    }

    it("auto-advances to step 2 when repo is ready", async () => {
      const wrapper = await mountAtStep2([]);

      expect(wrapper.find('textarea[id="identity"]').exists()).toBe(true);
      expect(wrapper.find('input[id="repo-url"]').exists()).toBe(false);
    });

    it("fetches and displays recipients", async () => {
      const recipients: RecipientInfo[] = [
        { public_key: "age1abc123", comment: "Alice", key_type: "x25519" },
        { public_key: "age1def456", comment: null, key_type: "x25519" },
      ];
      const wrapper = await mountAtStep2(recipients);

      expect(invoke).toHaveBeenCalledWith("list_recipients");
      expect(wrapper.text()).toContain("age1abc123");
      expect(wrapper.text()).toContain("Alice");
      expect(wrapper.text()).toContain("age1def456");
    });

    it("shows message when no recipients found", async () => {
      const wrapper = await mountAtStep2([]);

      expect(wrapper.text()).toContain("fresh repository with no recipients yet");
    });

    it("on Android, warns a plugin-recipient store is read-only here", async () => {
      // Mock by command name (not mountAtStep2's order-based queue): with
      // secureAvailable true, SetupPage's screen-capture claim fires a
      // set_secure invoke that would otherwise shift the mockResolvedValueOnce
      // queue and starve list_recipients. Matching by cmd is robust to that.
      vi.mocked(invoke).mockImplementation(async (cmd: string) => {
        if (cmd === "is_repo_ready") return true;
        if (cmd === "list_recipients")
          return [
            {
              public_key: "age1yubikey1dummy",
              comment: null,
              key_type: "plugin",
            },
          ];
        return undefined; // set_secure etc. resolve harmlessly
      });
      const wrapper = mountPage(true, "android");
      await flushPromises();

      // platform 'android' + a plugin recipient → the read-only notice.
      // Wrapping a file key to a plugin recipient needs the age-plugin-<name>
      // binary, which can't run on Android; the store can't be written from
      // this device. (The notice deliberately doesn't claim read access — a
      // plugin-only store isn't readable here either.)
      expect(wrapper.text()).toContain("can't create or edit");
    });

    it("on desktop, suppresses the plugin-recipient read-only notice", async () => {
      const recipients: RecipientInfo[] = [
        { public_key: "age1yubikey1dummy", comment: null, key_type: "plugin" },
      ];
      const wrapper = await mountAtStep2(recipients); // desktop (available=false)

      // Desktop can install the plugin binary, so the store is writable there —
      // the Android-only read-only notice must not show.
      expect(wrapper.text()).not.toContain("can't create or edit");
    });

    it("highlights the recipient matching a pasted identity", async () => {
      vi.mocked(invoke)
        .mockResolvedValueOnce(true) // is_repo_ready
        .mockResolvedValueOnce([
          { public_key: "age1abc123", comment: "Alice", key_type: "x25519" },
          { public_key: "age1def456", comment: null, key_type: "x25519" },
        ]) // list_recipients
        .mockResolvedValueOnce({
          key_type: "x25519",
          encrypted: false,
          recipient: "age1def456",
        }); // validate_identity
      const wrapper = mountPage();
      await flushPromises();

      await wrapper.find('textarea[id="identity"]').setValue("AGE-SECRET-KEY-1XYZ");
      await flushPromises(); // resolve validate_identity

      // The matching recipient is highlighted; the other is not.
      expect(wrapper.find("[data-pubkey='age1def456']").classes()).toContain("border-accent");
      expect(wrapper.find("[data-pubkey='age1abc123']").classes()).not.toContain("border-accent");
    });

    it("hard-blocks submit when the pasted identity matches no recipient", async () => {
      vi.mocked(invoke)
        .mockResolvedValueOnce(true) // is_repo_ready
        .mockResolvedValueOnce([{ public_key: "age1abc123", comment: "Alice", key_type: "x25519" }]) // list_recipients
        .mockResolvedValueOnce({
          key_type: "x25519",
          encrypted: false,
          recipient: "age1nomatch",
        }); // validate_identity
      const wrapper = mountPage();
      await flushPromises();

      await wrapper.find('textarea[id="identity"]').setValue("AGE-SECRET-KEY-1XYZ");
      await flushPromises();
      await wrapper.find("form").trigger("submit.prevent");
      await flushPromises();

      expect(wrapper.find("[role='alert']").text()).toContain("doesn't match any recipient");
      expect(invoke).not.toHaveBeenCalledWith("complete_setup", expect.anything());
    });

    it("proceeds with any identity when the repo has no recipients (bootstrap)", async () => {
      vi.mocked(invoke)
        .mockResolvedValueOnce(true) // is_repo_ready
        .mockResolvedValueOnce([]) // list_recipients (empty)
        .mockResolvedValueOnce({
          key_type: "x25519",
          encrypted: false,
          recipient: "age1derived",
        }) // validate_identity
        .mockResolvedValueOnce(undefined); // complete_setup
      const wrapper = mountPage();
      await flushPromises();

      await wrapper.find('textarea[id="identity"]').setValue("AGE-SECRET-KEY-1XYZ");
      await flushPromises();
      await wrapper.find("form").trigger("submit.prevent");
      await flushPromises();

      expect(invoke).toHaveBeenCalledWith("complete_setup", {
        identity: "AGE-SECRET-KEY-1XYZ",
        passphrase: null,
      });
    });

    it("calls complete_setup with identity", async () => {
      vi.mocked(invoke)
        .mockResolvedValueOnce(true) // is_repo_ready
        .mockResolvedValueOnce([]) // list_recipients
        .mockResolvedValueOnce({
          key_type: "x25519",
          encrypted: false,
          recipient: "age1derived",
        }) // validate_identity
        .mockResolvedValueOnce(undefined); // complete_setup

      const wrapper = mountPage();
      await flushPromises();

      await wrapper.find('textarea[id="identity"]').setValue("AGE-SECRET-KEY-1abc");
      await flushPromises(); // resolve validate_identity
      await wrapper.find("form").trigger("submit.prevent");
      await flushPromises();

      expect(invoke).toHaveBeenCalledWith("complete_setup", {
        identity: "AGE-SECRET-KEY-1abc",
        passphrase: null,
      });
    });

    it("blocks complete_setup when the seal passphrase and confirm do not match", async () => {
      vi.mocked(invoke)
        .mockResolvedValueOnce(true) // is_repo_ready → skip to step 2
        .mockResolvedValueOnce([]) // list_recipients
        .mockResolvedValueOnce({
          key_type: "x25519",
          encrypted: false,
          recipient: "age1derived",
        }); // validate_identity (watch fires on paste)

      const wrapper = mountPage();
      await flushPromises();

      // Pasting an x25519 key reveals the optional seal PassphraseField.
      await wrapper.find('textarea[id="identity"]').setValue("AGE-SECRET-KEY-1abc");
      await flushPromises();

      await wrapper.find('input[id="identity-passphrase"]').setValue("secret");
      await wrapper.find('input[id="identity-passphrase-confirm"]').setValue("different");
      // Ack first so the mismatch is what blocks submit (not the ack gate).
      await wrapper.find('input[type="checkbox"]').setValue(true);
      await wrapper.find("form").trigger("submit.prevent");
      await flushPromises();

      // Mismatch must block the save — the identity must not be persisted with a
      // passphrase the user can't reproduce (gpm can't recover it).
      expect(invoke).not.toHaveBeenCalledWith("complete_setup", expect.anything());
      expect(wrapper.text()).toContain("Passphrases do not match");
    });

    it("x25519: gates Complete Setup on the unrecoverable ack once a passphrase is typed", async () => {
      vi.mocked(invoke)
        .mockResolvedValueOnce(true) // is_repo_ready
        .mockResolvedValueOnce([]) // list_recipients
        .mockResolvedValueOnce({
          key_type: "x25519",
          encrypted: false,
          recipient: "age1derived",
        }) // validate_identity
        .mockResolvedValueOnce(undefined); // complete_setup

      const wrapper = mountPage();
      await flushPromises();
      await wrapper.find('textarea[id="identity"]').setValue("AGE-SECRET-KEY-1abc");
      await flushPromises();

      await wrapper.find('input[id="identity-passphrase"]').setValue("secret");
      await wrapper.find('input[id="identity-passphrase-confirm"]').setValue("secret");

      // Ack present + unchecked → Complete Setup disabled; submit is blocked.
      const ack = wrapper.find('input[type="checkbox"]');
      expect(ack.exists()).toBe(true);
      expect((ack.element as HTMLInputElement).checked).toBe(false);
      const completeBtn = wrapper
        .findAll("button")
        .find((b) => b.text().includes("Complete Setup"))!;
      expect((completeBtn.element as HTMLButtonElement).disabled).toBe(true);
      await wrapper.find("form").trigger("submit.prevent");
      await flushPromises();
      expect(invoke).not.toHaveBeenCalledWith("complete_setup", expect.anything());

      // Acknowledge → Complete Setup enables and complete_setup fires.
      await ack.setValue(true);
      expect(
        (
          wrapper.findAll("button").find((b) => b.text().includes("Complete Setup"))!
            .element as HTMLButtonElement
        ).disabled,
      ).toBe(false);
      await wrapper.find("form").trigger("submit.prevent");
      await flushPromises();
      expect(invoke).toHaveBeenCalledWith("complete_setup", {
        identity: "AGE-SECRET-KEY-1abc",
        passphrase: "secret",
      });
    });

    it("x25519: editing the passphrase after acking forces a re-ack", async () => {
      vi.mocked(invoke)
        .mockResolvedValueOnce(true)
        .mockResolvedValueOnce([])
        .mockResolvedValueOnce({
          key_type: "x25519",
          encrypted: false,
          recipient: "age1derived",
        });
      const wrapper = mountPage();
      await flushPromises();
      await wrapper.find('textarea[id="identity"]').setValue("AGE-SECRET-KEY-1abc");
      await flushPromises();
      await wrapper.find('input[id="identity-passphrase"]').setValue("secret");
      await wrapper.find('input[id="identity-passphrase-confirm"]').setValue("secret");
      await wrapper.find('input[type="checkbox"]').setValue(true);

      // Editing the passphrase invalidates the ack.
      await wrapper.find('input[id="identity-passphrase"]').setValue("changed");
      await wrapper.find('input[id="identity-passphrase-confirm"]').setValue("changed");
      expect((wrapper.find('input[type="checkbox"]').element as HTMLInputElement).checked).toBe(
        false,
      );
    });

    it("x25519: pasting a different identity after acking forces a re-ack", async () => {
      vi.mocked(invoke)
        .mockResolvedValueOnce(true)
        .mockResolvedValueOnce([])
        .mockResolvedValueOnce({
          key_type: "x25519",
          encrypted: false,
          recipient: "age1first",
        })
        .mockResolvedValueOnce({
          key_type: "x25519",
          encrypted: false,
          recipient: "age1second",
        });
      const wrapper = mountPage();
      await flushPromises();
      await wrapper.find('textarea[id="identity"]').setValue("AGE-SECRET-KEY-1aaa");
      await flushPromises();
      await wrapper.find('input[id="identity-passphrase"]').setValue("secret");
      await wrapper.find('input[id="identity-passphrase-confirm"]').setValue("secret");
      await wrapper.find('input[type="checkbox"]').setValue(true);

      // Pasting a different identity invalidates the ack.
      await wrapper.find('textarea[id="identity"]').setValue("AGE-SECRET-KEY-1bbb");
      await flushPromises();
      expect((wrapper.find('input[type="checkbox"]').element as HTMLInputElement).checked).toBe(
        false,
      );
    });

    it("x25519: empty (plaintext) passphrase shows no ack and Complete Setup is not gated", async () => {
      vi.mocked(invoke)
        .mockResolvedValueOnce(true) // is_repo_ready
        .mockResolvedValueOnce([]) // list_recipients
        .mockResolvedValueOnce({
          key_type: "x25519",
          encrypted: false,
          recipient: "age1derived",
        }); // validate_identity

      const wrapper = mountPage();
      await flushPromises();
      await wrapper.find('textarea[id="identity"]').setValue("AGE-SECRET-KEY-1abc");
      await flushPromises();

      // No passphrase typed → plaintext → no lockout risk → no ack.
      expect(wrapper.find('input[type="checkbox"]').exists()).toBe(false);
      const completeBtn = wrapper
        .findAll("button")
        .find((b) => b.text().includes("Complete Setup"))!;
      expect((completeBtn.element as HTMLButtonElement).disabled).toBe(false);
    });

    it("navigates to entries on success", async () => {
      vi.mocked(invoke)
        .mockResolvedValueOnce(true) // is_repo_ready
        .mockResolvedValueOnce([]) // list_recipients
        .mockResolvedValueOnce({
          key_type: "x25519",
          encrypted: false,
          recipient: "age1derived",
        }) // validate_identity
        .mockResolvedValueOnce(undefined); // complete_setup

      const wrapper = mountPage();
      await flushPromises();

      await wrapper.find('textarea[id="identity"]').setValue("AGE-SECRET-KEY-1abc");
      await flushPromises(); // resolve validate_identity
      await wrapper.find("form").trigger("submit.prevent");
      await flushPromises();

      expect(mockReplace).toHaveBeenCalledWith({ name: "entries" });
    });

    it("shows error when identity is empty", async () => {
      const wrapper = await mountAtStep2([]);

      await wrapper.find('textarea[id="identity"]').setValue("");
      await wrapper.find("form").trigger("submit.prevent");
      await flushPromises();

      expect(wrapper.find("[role='alert']").text()).toBe("Age identity is required");
    });

    it("shows error when identity format is invalid", async () => {
      const wrapper = await mountAtStep2([]);

      await wrapper.find('textarea[id="identity"]').setValue("not-a-valid-key");
      await wrapper.find("form").trigger("submit.prevent");
      await flushPromises();

      expect(wrapper.find("[role='alert']").text()).toBe(
        "Identity must be an age key (AGE-SECRET-KEY-...) or SSH private key",
      );
    });

    it.each(["", "AGE-SECRET-KEY-PQ-1"])(
      "ignores a late match after editing to %j",
      async (value) => {
        const wrapper = await mountAtStep2([
          { public_key: "age1pq1stale", comment: null, key_type: "post_quantum" },
        ]);
        let resolve!: (value: unknown) => void;
        vi.mocked(invoke).mockReturnValueOnce(
          new Promise((done) => {
            resolve = done;
          }),
        );
        const input = wrapper.get("#identity");
        await input.setValue("AGE-SECRET-KEY-PQ-1XYZ");
        await input.setValue(value);
        resolve({ key_type: "post_quantum", encrypted: false, recipient: "age1pq1stale" });
        await flushPromises();
        expect(wrapper.get("[data-pubkey='age1pq1stale']").classes()).not.toContain(
          "border-accent",
        );
        if (!value) expect(wrapper.find("#identity-passphrase").exists()).toBe(false);
      },
    );

    it("matches a pasted hybrid identity and offers passphrase protection", async () => {
      const recipient = "age1pq1example";
      const wrapper = await mountAtStep2([
        { public_key: recipient, comment: null, key_type: "post_quantum" },
      ]);
      vi.mocked(invoke).mockResolvedValueOnce({
        key_type: "post_quantum",
        encrypted: false,
        recipient,
      });
      await wrapper
        .find('textarea[id="identity"]')
        .setValue(`# created: 2026-12-26\n# public key: ${recipient}\nAGE-SECRET-KEY-PQ-1XYZ\n`);
      await flushPromises();

      expect(wrapper.find(`[data-pubkey='${recipient}']`).classes()).toContain("border-accent");
      expect(wrapper.find("#identity-passphrase").exists()).toBe(true);
    });

    it("shows an unsupported alert for an age-plugin identity", async () => {
      const wrapper = await mountAtStep2([]);

      await wrapper.find('textarea[id="identity"]').setValue("AGE-PLUGIN-YUBIKEY-1XYZ");
      await flushPromises();

      expect(wrapper.text()).toContain("age-plugin identities aren't supported for decryption");
    });

    it("verifies an encrypted SSH paste and highlights the match", async () => {
      vi.mocked(invoke)
        .mockResolvedValueOnce(true) // is_repo_ready
        .mockResolvedValueOnce([
          {
            public_key: "ssh-ed25519 AAAAmatch",
            comment: null,
            key_type: "ssh_ed25519",
          },
        ]) // list_recipients
        .mockResolvedValueOnce({
          key_type: "ssh_ed25519",
          encrypted: true,
          recipient: null,
        }) // validate_identity (encrypted → no recipient yet)
        .mockResolvedValueOnce({ recipient: "ssh-ed25519 AAAAmatch" }); // verify_pasted_identity
      const wrapper = mountPage();
      await flushPromises();

      await wrapper
        .find('textarea[id="identity"]')
        .setValue("-----BEGIN OPENSSH PRIVATE KEY-----\nbody\n-----END OPENSSH PRIVATE KEY-----");
      await flushPromises(); // validate_identity → encrypted SSH detected

      await wrapper.find('input[id="passphrase"]').setValue("the-pass");
      await wrapper
        .findAll("button")
        .find((b) => b.text().includes("Verify"))!
        .trigger("click");
      await flushPromises();

      expect(invoke).toHaveBeenCalledWith("verify_pasted_identity", {
        identity: "-----BEGIN OPENSSH PRIVATE KEY-----\nbody\n-----END OPENSSH PRIVATE KEY-----",
        passphrase: "the-pass",
      });
      expect(wrapper.find("[data-pubkey='ssh-ed25519 AAAAmatch']").classes()).toContain(
        "border-accent",
      );
    });

    it("shows a wrong-passphrase error for an encrypted SSH paste", async () => {
      vi.mocked(invoke)
        .mockResolvedValueOnce(true) // is_repo_ready
        .mockResolvedValueOnce([
          {
            public_key: "ssh-ed25519 AAAAmatch",
            comment: null,
            key_type: "ssh_ed25519",
          },
        ]) // list_recipients
        .mockResolvedValueOnce({
          key_type: "ssh_ed25519",
          encrypted: true,
          recipient: null,
        }) // validate_identity
        .mockRejectedValueOnce({
          code: "WRONG_PASSPHRASE",
          message: "wrong",
        }); // verify_pasted_identity
      const wrapper = mountPage();
      await flushPromises();

      await wrapper
        .find('textarea[id="identity"]')
        .setValue("-----BEGIN OPENSSH PRIVATE KEY-----\nbody\n-----END OPENSSH PRIVATE KEY-----");
      await flushPromises();

      await wrapper.find('input[id="passphrase"]').setValue("bad-pass");
      await wrapper
        .findAll("button")
        .find((b) => b.text().includes("Verify"))!
        .trigger("click");
      await flushPromises();

      expect(wrapper.find("[role='alert']").text()).toContain("Wrong passphrase");
    });

    it("encrypted SSH paste shows no unrecoverable ack (verify field is not a new passphrase)", async () => {
      vi.mocked(invoke)
        .mockResolvedValueOnce(true) // is_repo_ready
        .mockResolvedValueOnce([]) // list_recipients
        .mockResolvedValueOnce({
          key_type: "ssh_ed25519",
          encrypted: true,
          recipient: null,
        }); // validate_identity
      const wrapper = mountPage();
      await flushPromises();
      await wrapper
        .find('textarea[id="identity"]')
        .setValue("-----BEGIN OPENSSH PRIVATE KEY-----\nbody\n-----END OPENSSH PRIVATE KEY-----");
      await flushPromises();

      // The SSH passphrase field decrypts an existing key (BaseInput), it does
      // not set a new seal passphrase → no unrecoverable ack.
      expect(wrapper.find('input[id="passphrase"]').exists()).toBe(true);
      expect(wrapper.find('input[type="checkbox"]').exists()).toBe(false);
      expect(wrapper.text()).not.toContain("cannot be recovered");
    });

    it("displays error from complete_setup failure", async () => {
      vi.mocked(invoke)
        .mockResolvedValueOnce(true) // is_repo_ready
        .mockResolvedValueOnce([]) // list_recipients
        .mockResolvedValueOnce({
          key_type: "x25519",
          encrypted: false,
          recipient: "age1derived",
        }) // validate_identity
        .mockRejectedValueOnce({
          code: "INVALID_IDENTITY",
          message: "Identity does not match any recipient",
        }); // complete_setup

      const wrapper = mountPage();
      await flushPromises();

      await wrapper.find('textarea[id="identity"]').setValue("AGE-SECRET-KEY-1abc");
      await flushPromises(); // resolve validate_identity
      await wrapper.find("form").trigger("submit.prevent");
      await flushPromises();

      expect(wrapper.find("[role='alert']").text()).toBe("Identity does not match any recipient");
    });
  });

  // ── Step 2: File upload ────────────────────────────────────────────────

  describe("step 2 file upload", () => {
    // Mount directly at step 2 (repo ready, empty recipients) and return the
    // "Upload identity file…" button.
    async function mountStep2WithUpload() {
      vi.mocked(invoke)
        .mockResolvedValueOnce(true) // is_repo_ready
        .mockResolvedValueOnce([]); // list_recipients
      const wrapper = mountPage();
      await flushPromises();
      const pickBtn = wrapper
        .findAll("button")
        .find((b) => b.text().includes("Upload identity file"));
      return { wrapper, pickBtn };
    }

    it("picks an unencrypted file and shows its public key", async () => {
      vi.mocked(invoke)
        .mockResolvedValueOnce(true) // is_repo_ready
        .mockResolvedValueOnce([]) // list_recipients
        .mockResolvedValueOnce({
          key_type: "x25519",
          encrypted: false,
          filename: "key.txt",
          recipient: "age1abc1234567890",
        }); // pick_identity_file

      const wrapper = mountPage();
      await flushPromises();

      const pickBtn = wrapper
        .findAll("button")
        .find((b) => b.text().includes("Upload identity file"));
      await pickBtn!.trigger("click");
      await flushPromises();

      expect(invoke).toHaveBeenCalledWith("pick_identity_file");
      expect(wrapper.text()).toContain("key.txt");
      expect(wrapper.text()).toContain("Public key");
      expect(wrapper.text()).toContain("age1abc1234567890");
      // Bytes never enter the textarea — it's disabled in file mode.
      expect(
        (wrapper.find('textarea[id="identity"]').element as HTMLTextAreaElement).disabled,
      ).toBe(true);
    });

    it("shows no error when the picker is cancelled", async () => {
      vi.mocked(invoke)
        .mockResolvedValueOnce(true) // is_repo_ready
        .mockResolvedValueOnce([]) // list_recipients
        .mockRejectedValueOnce({ code: "CANCELLED", message: "cancelled" });

      const wrapper = mountPage();
      await flushPromises();
      const pickBtn = wrapper
        .findAll("button")
        .find((b) => b.text().includes("Upload identity file"));
      await pickBtn!.trigger("click");
      await flushPromises();

      expect(wrapper.find("[role='alert']").exists()).toBe(false);
    });

    it("shows an error when the picker fails (non-cancel)", async () => {
      vi.mocked(invoke)
        .mockResolvedValueOnce(true) // is_repo_ready
        .mockResolvedValueOnce([]) // list_recipients
        .mockRejectedValueOnce({
          code: "INVALID_IDENTITY",
          message: "Not a key",
        });

      const wrapper = mountPage();
      await flushPromises();
      const pickBtn = wrapper
        .findAll("button")
        .find((b) => b.text().includes("Upload identity file"));
      await pickBtn!.trigger("click");
      await flushPromises();

      expect(wrapper.find("[role='alert']").text()).toBe("Not a key");
    });

    it("saves a picked identity via complete_setup_from_file", async () => {
      vi.mocked(invoke)
        .mockResolvedValueOnce(true) // is_repo_ready
        .mockResolvedValueOnce([]) // list_recipients
        .mockResolvedValueOnce({
          key_type: "x25519",
          encrypted: false,
          filename: "key.txt",
          recipient: "age1abc1234567890",
        }) // pick_identity_file
        .mockResolvedValueOnce(undefined); // complete_setup_from_file

      const wrapper = mountPage();
      await flushPromises();
      await wrapper
        .findAll("button")
        .find((b) => b.text().includes("Upload identity file"))!
        .trigger("click");
      await flushPromises();

      await wrapper.find("form").trigger("submit.prevent");
      await flushPromises();

      expect(invoke).toHaveBeenCalledWith("complete_setup_from_file", {
        passphrase: null,
      });
    });

    it("hard-blocks submit when a picked file matches no recipient", async () => {
      vi.mocked(invoke)
        .mockResolvedValueOnce(true) // is_repo_ready
        .mockResolvedValueOnce([{ public_key: "age1abc123", comment: "Alice", key_type: "x25519" }]) // list_recipients
        .mockResolvedValueOnce({
          key_type: "x25519",
          encrypted: false,
          filename: "key.txt",
          recipient: "age1different",
        }); // pick_identity_file — non-matching recipient
      const wrapper = mountPage();
      await flushPromises();
      await wrapper
        .findAll("button")
        .find((b) => b.text().includes("Upload identity file"))!
        .trigger("click");
      await flushPromises();

      await wrapper.find("form").trigger("submit.prevent");
      await flushPromises();

      expect(wrapper.find("[role='alert']").text()).toContain("doesn't match any recipient");
      expect(invoke).not.toHaveBeenCalledWith("complete_setup_from_file", expect.anything());
    });

    it("ignores a delayed paste error after switching to a picked key", async () => {
      const { wrapper, pickBtn } = await mountStep2WithUpload();
      let reject!: (error: unknown) => void;
      vi.mocked(invoke).mockReturnValueOnce(
        new Promise((_, fail) => {
          reject = fail;
        }),
      );
      await wrapper.get("#identity").setValue("AGE-SECRET-KEY-PQ-1XYZ");
      vi.mocked(invoke).mockResolvedValueOnce({
        key_type: "x25519",
        encrypted: false,
        filename: "next.txt",
        recipient: "age1next",
      });
      await pickBtn!.trigger("click");
      await flushPromises();
      reject(new Error("rejected paste"));
      await flushPromises();
      expect(wrapper.text()).toContain("age1next");
      expect(wrapper.text()).not.toContain("doesn't look like a valid age or SSH key");
    });

    it("labels a wrapped age file only after its hybrid identity is verified", async () => {
      const { wrapper, pickBtn } = await mountStep2WithUpload();
      vi.mocked(invoke).mockResolvedValueOnce({
        key_type: "age_encrypted",
        encrypted: true,
        filename: "identity.age",
        recipient: null,
      });
      await pickBtn!.trigger("click");
      await flushPromises();
      expect(wrapper.text()).not.toContain("x25519");
      expect(wrapper.text()).not.toContain("Age (PQ)");
      vi.mocked(invoke).mockResolvedValueOnce({
        key_type: "post_quantum",
        recipient: "age1pq1derived",
      });
      await wrapper.get('input[type="password"]').setValue("test-pass");
      await wrapper
        .findAll("button")
        .find((b) => b.text().includes("Unlock & verify"))!
        .trigger("click");
      await flushPromises();
      expect(wrapper.text()).toContain("Age (PQ)");
      expect(wrapper.text()).toContain("age1pq1derived");
    });

    it("ignores verification of a removed file after another file is picked", async () => {
      const { wrapper, pickBtn } = await mountStep2WithUpload();
      vi.mocked(invoke).mockResolvedValueOnce({
        key_type: "age_encrypted",
        encrypted: true,
        filename: "first.age",
        recipient: null,
      });
      await pickBtn!.trigger("click");
      await flushPromises();
      let resolve!: (value: unknown) => void;
      vi.mocked(invoke).mockReturnValueOnce(
        new Promise((done) => {
          resolve = done;
        }),
      );
      await wrapper.get('input[type="password"]').setValue("test-pass");
      await wrapper
        .findAll("button")
        .find((b) => b.text().includes("Unlock & verify"))!
        .trigger("click");
      await wrapper
        .findAll("button")
        .find((b) => b.text() === "Remove")!
        .trigger("click");
      await flushPromises();
      vi.mocked(invoke).mockResolvedValueOnce({
        key_type: "x25519",
        encrypted: false,
        filename: "next.txt",
        recipient: "age1next",
      });
      await wrapper
        .findAll("button")
        .find((b) => b.text().includes("Upload identity file"))!
        .trigger("click");
      await flushPromises();
      resolve({ key_type: "post_quantum", recipient: "age1pq1previous" });
      await flushPromises();
      expect(wrapper.text()).toContain("next.txt");
      expect(wrapper.text()).toContain("age1next");
      expect(wrapper.text()).not.toContain("age1pq1previous");
    });

    it("unlocks an encrypted file and reveals its public key", async () => {
      vi.mocked(invoke)
        .mockResolvedValueOnce(true) // is_repo_ready
        .mockResolvedValueOnce([]) // list_recipients
        .mockResolvedValueOnce({
          key_type: "ssh_ed25519",
          encrypted: true,
          filename: "id_ed25519",
          recipient: null,
        }); // pick_identity_file — encrypted, no recipient yet

      const wrapper = mountPage();
      await flushPromises();
      await wrapper
        .findAll("button")
        .find((b) => b.text().includes("Upload identity file"))!
        .trigger("click");
      await flushPromises();

      // Encrypted: no public key yet, the unlock form is shown instead.
      expect(wrapper.text()).not.toContain("Public key");
      const unlockBtn = wrapper.findAll("button").find((b) => b.text().includes("Unlock & verify"));
      expect(unlockBtn).toBeDefined();

      vi.mocked(invoke).mockResolvedValueOnce({
        key_type: "ssh_ed25519",
        recipient: "ssh-ed25519 AAAAderivedrecipient",
      }); // verify_picked_identity
      await wrapper.find('input[type="password"]').setValue("the-passphrase");
      await unlockBtn!.trigger("click");
      await flushPromises();

      expect(invoke).toHaveBeenCalledWith("verify_picked_identity", {
        passphrase: "the-passphrase",
      });
      expect(wrapper.text()).toContain("Public key");
    });

    it("discards the file when the passphrase is wrong", async () => {
      vi.mocked(invoke)
        .mockResolvedValueOnce(true) // is_repo_ready
        .mockResolvedValueOnce([]) // list_recipients
        .mockResolvedValueOnce({
          key_type: "ssh_ed25519",
          encrypted: true,
          filename: "id_ed25519",
          recipient: null,
        }) // pick_identity_file
        .mockRejectedValueOnce({
          code: "WRONG_PASSPHRASE",
          message: "wrong",
        }); // verify_picked_identity

      const wrapper = mountPage();
      await flushPromises();
      await wrapper
        .findAll("button")
        .find((b) => b.text().includes("Upload identity file"))!
        .trigger("click");
      await flushPromises();

      await wrapper.find('input[type="password"]').setValue("bad-pass");
      await wrapper
        .findAll("button")
        .find((b) => b.text().includes("Unlock & verify"))!
        .trigger("click");
      await flushPromises();

      // File abandoned → error shown and back to paste mode.
      expect(wrapper.find("[role='alert']").text()).toContain("discarded");
      expect(wrapper.findAll("button").some((b) => b.text().includes("Upload identity file"))).toBe(
        true,
      );
    });

    it("removes a picked file and returns to paste mode", async () => {
      const { wrapper, pickBtn } = await mountStep2WithUpload();
      vi.mocked(invoke).mockResolvedValueOnce({
        key_type: "x25519",
        encrypted: false,
        filename: "key.txt",
        recipient: "age1abc1234567890",
      });
      await pickBtn!.trigger("click");
      await flushPromises();

      const removeBtn = wrapper.findAll("button").find((b) => b.text() === "Remove");
      await removeBtn!.trigger("click");
      await flushPromises();

      expect(invoke).toHaveBeenCalledWith("clear_pending_identity");
      // Upload button reappears in paste mode.
      expect(wrapper.findAll("button").some((b) => b.text().includes("Upload identity file"))).toBe(
        true,
      );
    });
  });

  // ── Back navigation ────────────────────────────────────────────────────

  describe("navigation between steps", () => {
    it("goes back to step 1 when back button clicked", async () => {
      vi.mocked(invoke)
        .mockResolvedValueOnce(true) // is_repo_ready
        .mockResolvedValueOnce([]); // list_recipients

      const wrapper = mountPage();
      await flushPromises();

      // Should be on step 2
      expect(wrapper.find('textarea[id="identity"]').exists()).toBe(true);

      // Click back — the IdentitySetupForm back button carries
      // aria-label="Back" (matching the other pages' back buttons).
      const backBtn = wrapper.find('button[aria-label="Back"]');
      await backBtn.trigger("click");
      await flushPromises();

      // Should be on step 1
      expect(wrapper.find('input[id="repo-url"]').exists()).toBe(true);
    });

    it("keeps the hoisted git credentials across a step 1→2→1 round-trip", async () => {
      vi.mocked(invoke).mockImplementation(async (cmd: string) => {
        if (cmd === "is_repo_ready") return false; // start at step 1
        return undefined; // clone_repo succeeds → advance to step 2
      });
      const wrapper = mountPage();
      await flushPromises();
      await fillStep1(wrapper, {
        repoUrl: "https://github.com/user/repo.git",
        pat: "keep-me",
      });
      await submitStep1(wrapper);
      expect(wrapper.find('textarea[id="identity"]').exists()).toBe(true); // step 2

      // Back to step 1. CloneFlow itself stays mounted (only its v-if child
      // swaps), so the hoisted `pat` must survive — useWipeOnLeave must NOT fire
      // on an internal step change.
      await wrapper.find('button[aria-label="Back"]').trigger("click");
      await flushPromises();
      expect((wrapper.find('input[id="pat"]').element as HTMLInputElement).value).toBe("keep-me");
    });

    it("wipes the hoisted git credentials when the clone flow is left", async () => {
      vi.mocked(invoke).mockImplementation(async (cmd: string) => {
        if (cmd === "is_repo_ready") return false;
        return undefined;
      });
      const wrapper = mountPage();
      await flushPromises();
      await fillStep1(wrapper, {
        repoUrl: "https://github.com/user/repo.git",
        pat: "leak-me",
      });
      expect((wrapper.find('input[id="pat"]').element as HTMLInputElement).value).toBe("leak-me");

      // Clone→Create unmounts CloneFlow (useWipeOnLeave fires the wipe); back to
      // Clone remounts it fresh, so the wiped `pat` is gone.
      await wrapper.find('button[aria-labelledby="setup-mode-legend"]').trigger("click");
      await flushPromises();
      await wrapper.findAll('input[type="radio"][name="setup-mode"]')[1]!.trigger("change"); // create
      await flushPromises();
      await wrapper.find('button[aria-labelledby="setup-mode-legend"]').trigger("click");
      await flushPromises();
      await wrapper.findAll('input[type="radio"][name="setup-mode"]')[0]!.trigger("change"); // clone
      await flushPromises();
      expect((wrapper.find('input[id="pat"]').element as HTMLInputElement).value).toBe("");
    });
  });

  // ── SSH URL support (step 1) ──────────────────────────────────────────

  describe("SSH URL support", () => {
    it("shows SSH key field for git@ URL", async () => {
      vi.mocked(invoke).mockResolvedValueOnce(false); // is_repo_ready

      const wrapper = mountPage();
      await flushPromises();
      await wrapper.find('input[id="repo-url"]').setValue("git@github.com:user/repo.git");
      await flushPromises();

      expect(wrapper.find('textarea[id="ssh-key"]').exists()).toBe(true);
      expect(wrapper.find('input[id="ssh-passphrase"]').exists()).toBe(true);
      expect(wrapper.find('input[id="pat"]').exists()).toBe(false);
    });

    it("shows SSH key field for ssh:// URL", async () => {
      vi.mocked(invoke).mockResolvedValueOnce(false); // is_repo_ready

      const wrapper = mountPage();
      await flushPromises();
      await wrapper.find('input[id="repo-url"]').setValue("ssh://git@github.com/user/repo.git");
      await flushPromises();

      expect(wrapper.find('textarea[id="ssh-key"]').exists()).toBe(true);
    });

    it("shows error when SSH key is empty for SSH URL", async () => {
      vi.mocked(invoke).mockResolvedValueOnce(false); // is_repo_ready

      const wrapper = mountPage();
      await flushPromises();
      await fillStep1(wrapper, {
        repoUrl: "git@github.com:user/repo.git",
        sshKey: "",
      });
      await submitStep1(wrapper);

      expect(wrapper.find("[role='alert']").text()).toBe(
        "SSH private key is required for SSH URLs",
      );
    });

    it("calls clone_repo with SSH args for git@ URL", async () => {
      vi.mocked(invoke)
        .mockResolvedValueOnce(false) // is_repo_ready
        .mockResolvedValueOnce(undefined); // clone_repo

      const wrapper = mountPage();
      await flushPromises();
      await fillStep1(wrapper, {
        repoUrl: "git@github.com:user/repo.git",
        sshKey: "test-ssh-key",
        sshPassphrase: "mypass",
      });
      await submitStep1(wrapper);

      expect(invoke).toHaveBeenCalledWith("clone_repo", {
        repoUrl: "git@github.com:user/repo.git",
        pat: null,
        sshKey: "test-ssh-key",
        sshPassphrase: "mypass",
      });
    });
  });

  // ── SSH key generation (step 1) ──────────────────────────────────────

  describe("SSH key generation", () => {
    it("shows generate tab when SSH URL and generate tab selected", async () => {
      vi.mocked(invoke).mockResolvedValueOnce(false); // is_repo_ready

      const wrapper = mountPage();
      await flushPromises();
      await wrapper.find('input[id="repo-url"]').setValue("git@github.com:user/repo.git");
      await flushPromises();

      // Click "Generate Key" tab (a BaseSegmentedControl radio, not a button)
      const genLabel = wrapper.findAll("label").find((l) => l.text().includes("Generate Key"));
      expect(genLabel).toBeDefined();
      await genLabel!.find('input[type="radio"]').trigger("change");
      await flushPromises();

      expect(wrapper.text()).toContain("Generate SSH Key");
      expect(wrapper.find('textarea[id="ssh-key"]').exists()).toBe(false);
    });

    it("generates key and displays public key", async () => {
      vi.mocked(invoke)
        .mockResolvedValueOnce(false) // is_repo_ready
        .mockResolvedValueOnce({
          public_key: "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIgenerated",
          private_key:
            "-----BEGIN OPENSSH PRIVATE KEY-----\ngen\n-----END OPENSSH PRIVATE KEY-----",
        });

      const wrapper = mountPage();
      await flushPromises();
      await wrapper.find('input[id="repo-url"]').setValue("git@github.com:user/repo.git");
      await flushPromises();

      // Switch to Generate tab (a BaseSegmentedControl radio, not a button)
      const genLabel = wrapper.findAll("label").find((l) => l.text().includes("Generate Key"));
      await genLabel!.find('input[type="radio"]').trigger("change");
      await flushPromises();

      // Click generate button
      const genButton = wrapper
        .findAll("button[type='button']")
        .find((b) => b.text().includes("Generate SSH Key"));
      expect(genButton).toBeDefined();
      await genButton!.trigger("click");
      await flushPromises();

      expect(invoke).toHaveBeenCalledWith("generate_ssh_key", {
        passphrase: null,
      });
      expect(wrapper.text()).toContain("ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIgenerated");
    });
  });
});

// Type used in tests
interface RecipientInfo {
  public_key: string;
  comment: string | null;
  key_type: "x25519" | "ssh_ed25519" | "ssh_rsa" | "plugin" | "post_quantum";
}
