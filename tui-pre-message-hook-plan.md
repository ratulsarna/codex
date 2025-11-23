# TUI pre‑message hook design plan

This document describes the plan for adding a **pre‑message hook** mechanism to the Codex TUI so that user messages can be transformed (e.g., time‑stamped, sanitized, augmented) before they are sent to the backend.

The goal here is to capture a concrete design that matches the current codebase and can be implemented in small, well‑scoped steps.

---

## 1. Scope and goals

**In scope (initial version)**

- TUI only (`codex-rs/tui`).
- **Pre‑message hook** only (no post‑hook yet).
- Text messages only:
  - Messages created via the bottom composer in the Chat UI.
  - Messages queued while a task is running (`queued_user_messages`).
  - The optional initial user message supplied in `ChatWidgetInit.initial_user_message`.
- Per‑project configuration only (configured under `[projects]` in `config.toml`).
- Hooks are optional and disabled by default.
- Hooks are **trusted** local scripts; Codex simply spawns them and uses their output.

**Out of scope (for now)**

- Non‑TUI frontends (e.g. `codex-cli` without the TUI).
- Post‑message hooks (after the backend response).
- Hooks for slash commands (e.g. `/status`, `/review`) or `!` shell commands.
- Global hooks applied to all projects.

---

## 2. Where user messages are created in the TUI

The TUI’s main user input path is in `codex-rs/tui/src/chatwidget.rs`:

- `ChatWidget` stores the active config and the bottom composer:
  - `config: codex_core::config::Config`
  - `bottom_pane: BottomPane`
  - `queued_user_messages: VecDeque<UserMessage>`
- The bottom composer lives in `tui/src/bottom_pane/mod.rs` and wraps `ChatComposer`.
- When the user presses Enter in the composer, `BottomPane::handle_key_event` returns `InputResult::Submitted(text)` (see `tui/src/bottom_pane/chat_composer.rs`).
- `ChatWidget::handle_user_input` handles that submission:
  - It constructs a `UserMessage { text, image_paths }`.
  - It calls `queue_user_message(user_message)`.
- `ChatWidget::queue_user_message`:
  - If a task is running (`bottom_pane.is_task_running()`), pushes into `queued_user_messages` and updates the preview banner via `refresh_queued_user_messages`.
  - Otherwise calls `submit_user_message(user_message)`.
- `ChatWidget::maybe_send_next_queued_input`:
  - Called when a turn completes.
  - Pops the next `UserMessage` from `queued_user_messages`.
  - Calls `submit_user_message(user_message)`.
- `ChatWidget::submit_user_message` is the **single place** where user messages become `Op::UserInput`:
  - Deconstructs `UserMessage { text, image_paths }`.
  - Early‑returns if both text and images are empty.
  - Special‑cases `!cmd` messages by running a local shell command (`Op::RunUserShellCommand`).
  - Otherwise:
    - Builds a `Vec<UserInput>`:
      - `UserInput::Text { text }` when `text` is non‑empty.
      - `UserInput::LocalImage { path }` for each attachment in `image_paths`.
    - Sends `Op::UserInput { items }` through `codex_op_tx`.
    - Sends `Op::AddToHistory` with the text for cross‑session history.
    - Adds a user prompt cell to the transcript via `history_cell::new_user_prompt`.

This function (`submit_user_message`) is the right place to inject the pre‑message hook logic so that:

- All TUI‑originated user messages go through the hook exactly once.
- Queued messages and initial messages are automatically covered.
- Only messages that actually become `Op::UserInput` are affected.

---

## 3. Configuration design (per‑project only)

Codex already supports:

- A global config loaded from `$CODEX_HOME/config.toml`, represented as `ConfigToml` in `codex-rs/core/src/config/mod.rs`.
- A `[tui]` root table in `config.toml`, mapped to `config::types::Tui`:
  - `tui.notifications` → `Config.tui_notifications`.
  - `tui.animations` → `Config.animations`.
- Per‑project configuration under a `[projects]` table:
  - `[projects."/absolute/path"]` → `ProjectConfig`.
  - Today `ProjectConfig` only includes a `trust_level` field, used for sandbox/approval defaults.
  - `Config` stores the resolved `active_project: ProjectConfig`.

### 3.1. New project‑level TUI config

We want hooks to be **project‑specific** only. To achieve this:

1. Extend `ProjectConfig` to include a project‑scoped TUI section:

   ```rust
   pub struct ProjectConfig {
       pub trust_level: Option<TrustLevel>,
       pub tui: Option<ProjectTuiConfig>, // new
   }
   ```

2. Introduce a new struct to hold TUI project config:

   ```rust
   #[derive(Deserialize, Debug, Clone, PartialEq, Default)]
   pub struct ProjectTuiConfig {
       pub pre_message_hook: Option<String>;
   }
   ```

   - Location: `codex-rs/core/src/config/types.rs` (next to the existing `Tui` and `Notifications` types) or in `config/mod.rs` if we want to keep all project‑related types together.
   - `pre_message_hook` is interpreted as a command or executable path (see execution semantics below).

3. Wire `ProjectConfig` to TOML:

   - `ConfigToml` already has:

     ```rust
     pub projects: Option<HashMap<String, ProjectConfig>>;
     ```

   - With the new `tui` field on `ProjectConfig`, TOML like the following will be supported:

     ```toml
     [projects]
     [projects."/absolute/path/to/project"]
     trust_level = "trusted"

     [projects."/absolute/path/to/project".tui]
     pre_message_hook = "/absolute/path/to/hooks/timestamp.sh"
     ```

4. Use in `Config`:

   - `Config::load_from_base_config_with_overrides` already computes `active_project: ProjectConfig` via `ConfigToml::get_active_project`.
   - No extra plumbing is needed beyond updating `ProjectConfig` and `get_active_project`; the computed `active_project` will include `tui.pre_message_hook` if present.
   - The TUI will read `config.active_project.tui.pre_message_hook` when deciding whether to run a hook.

### 3.2. Global vs project TUI config

- Root‑level `[tui]` remains the source of global TUI preferences:
  - Desktop notifications.
  - Animations.
- Project‑level `[projects."<path>".tui]` is **only** used for project‑specific behavior like hooks.
- The TUI will **not** read any hook configuration from the root `[tui]` table to avoid unintended global hooks.

---

## 4. Hook script contract

To keep hook scripts simple and compatible with bash and Python, the contract is **plain text in, plain text out**.

### 4.1. Input to the hook

- The hook is invoked as an external process using the configured `pre_message_hook` value as the executable/command.
- Codex writes the original message text to the script’s `stdin`:
  - Exactly the text the user submitted from the composer (after any TUI‑side formatting the composer applies, but before any backend processing).
  - May contain newlines.
  - No extra framing; the script reads until EOF.

### 4.2. Output from the hook

- Codex reads the script’s `stdout` up to a reasonable size limit (e.g. a few MiB).
- The output is treated as the new message text, with the following rules:
  - If the process exits with code `0` and `stdout` is non‑empty:
    - Strip **one** trailing newline (if present) to avoid common CLI echo artifacts.
    - Use the resulting string as the final text message.
  - If the process exits with code `0` but `stdout` is empty:
    - Treat the hook as a logical no‑op; keep the original message text.
  - If the process exits non‑zero, times out, or fails to spawn:
    - Log a warning via `tracing::warn!`.
    - Fall back to the original message text.

This design ensures that **any failure or misbehavior of the hook cannot block or break messaging**; the worst case is an extra 1‑second delay (see timeout) and the original message being used.

### 4.3. Timeout and size limits

- A fixed timeout of **1 second** applies to each hook invocation:
  - If the process does not exit within 1 second, Codex will:
    - Attempt to terminate the process.
    - Log a warning.
    - Use the original message text.
- Implementations should also cap the maximum amount of `stdout` that will be buffered (to protect the TUI from pathological scripts).
  - If the output exceeds this limit, Codex can truncate or treat it as a failure and fall back to the original text; either behavior should be logged.

### 4.4. Example hook script

Example `bash` hook that appends a timestamp on a new line:

```bash
#!/usr/bin/env bash

# Read entire message from stdin
input=$(cat)

echo "$input"
echo ""
echo "Current time: $(date -Iseconds)"
```

Configured via:

```toml
[projects]
[projects."/abs/path/to/project".tui]
pre_message_hook = "/abs/path/to/hooks/timestamp.sh"
```

---

## 5. Execution helper in TUI

We will add a small, reusable helper in the TUI crate to encapsulate the hook logic.

### 5.1. Helper API

Location (proposed): `codex-rs/tui/src/pre_message_hook.rs` or `tui/src/hooks.rs`.

Signature:

```rust
pub fn run_pre_message_hook(
    hook_cmd: &str,
    original_text: &str,
) -> String
```

Behavior:

- Spawns the external command given by `hook_cmd` using `std::process::Command` (blocking).
- Writes `original_text` to the child’s `stdin`.
- Reads `stdout` up to a size limit.
- Enforces the 1‑second timeout.
- Applies the success/failure rules described in §4 and returns either:
  - The transformed text from the hook, or
  - The original text if the hook fails or is a no‑op.

Logging:

- On spawn failure, timeout, non‑zero exit, or I/O errors:

  ```rust
  tracing::warn!(
      "pre_message_hook failed (command={hook_cmd}, error={err}); using original text",
  );
  ```

  or a similar message including timeout information.

### 5.2. Command interpretation

- For the initial version, `pre_message_hook` is treated as the executable/command path:
  - No shell is involved by default.
  - If users want complex shell logic, they can point it at a shell script.
- In future we can extend this to accept:
  - A list of arguments.
  - Or an explicit `["sh", "-c", "..."]` style value.

---

## 6. Integration into the ChatWidget flow

The integration point is `ChatWidget::submit_user_message` in `tui/src/chatwidget.rs`.

### 6.1. New helper method on ChatWidget

Add a private method:

```rust
impl ChatWidget {
    fn maybe_run_pre_hook(&self, text: String) -> String {
        let project_tui_config = self.config.active_project.tui.as_ref();
        let Some(hook_cmd) = project_tui_config.and_then(|t| t.pre_message_hook.as_deref()) else {
            return text;
        };
        run_pre_message_hook(hook_cmd, &text)
    }
}
```

Key properties:

- Uses `Config.active_project.tui.pre_message_hook` only; if not set, returns the text unchanged.
- Delegates to the helper described in §5 so that all hook logic (timeouts, logging, size limits) is centralized.

### 6.2. Applying the hook in submit_user_message

Current simplified structure of `submit_user_message`:

1. Deconstruct `UserMessage { text, image_paths }`.
2. Early‑return if both text and images are empty.
3. Special‑case shell commands:

   ```rust
   if let Some(stripped) = text.strip_prefix('!') {
       // Run local shell command via Op::RunUserShellCommand
       // ...
       return;
   }
   ```

4. Construct `Vec<UserInput>`:
   - `UserInput::Text { text: text.clone() }` if `text` is non‑empty.
   - `UserInput::LocalImage { path }` for each attachment.
5. Send `Op::UserInput { items }` through `codex_op_tx`.
6. If text is non‑empty:
   - Send `Op::AddToHistory { text: text.clone() }`.
   - Add a user prompt history cell.

Planned changes:

1. Keep the `!cmd` behavior **unhooked**:
   - Hooks are meant for messages sent to the model, not for local shell commands.
   - To avoid surprising behavior, we only apply hooks after ruling out the `!cmd` path.

2. Apply the hook immediately after the `!cmd` check and before constructing `UserInput`:

   ```rust
   let UserMessage { text, image_paths } = user_message;
   if text.is_empty() && image_paths.is_empty() {
       return;
   }

   // 1. Handle `!cmd` path without hooks.
   if let Some(stripped) = text.strip_prefix('!') {
       // existing shell command handling...
       return;
   }

   // 2. For regular messages, run the pre‑hook if configured.
   let text = self.maybe_run_pre_hook(text);
   ```

3. The rest of the function remains the same, but now uses the (possibly transformed) `text`:
   - `UserInput::Text { text: text.clone() }`.
   - `Op::AddToHistory { text: text.clone() }`.
   - `history_cell::new_user_prompt(text)`.

Effects:

- Initial messages (`initial_user_message`), queued messages, and immediate submissions all go through the hook via `submit_user_message`.
- Images are unaffected; we keep the `image_paths` vector as is and only transform the text.
- If the hook makes the message empty:
  - The `if text.is_empty() && image_paths.is_empty()` early‑return will still protect the backend from receiving an empty turn.
  - Images still send if present.

### 6.3. Queued messages and initial prompts

- `ChatWidget::queue_user_message` stores `UserMessage` unchanged (raw text + images).
  - This ensures we always apply the most recent hook configuration at send‑time.
- `maybe_send_next_queued_input` pulls a message from the queue and calls `submit_user_message`.
  - The hook will run there as described above.
- `on_session_configured`:
  - If `initial_user_message` is set, it is sent via `submit_user_message`.
  - The hook will run there as well, ensuring consistency with normal messages.

---

## 7. Error handling and logging

Summary of error‑handling behavior:

- If no hook is configured for the active project:
  - `maybe_run_pre_hook` returns the original text; no extra work is done.
- If a hook is configured:
  - Spawn failure, I/O error, non‑zero exit, timeout, or truncated output:
    - Log via `tracing::warn!` with the command and error.
    - Return the original text (fail‑open).
  - Exit code `0` and empty `stdout`:
    - Treat as a no‑op; return the original text.
  - Exit code `0` and non‑empty `stdout`:
    - Treat the output as the new text (with one trailing newline stripped).

User‑visible behavior:

- There is no new TUI banner or error message for hook failures; users see the same behavior as if hooks were not configured (except for the small additional latency when failures occur).
- This keeps the UX simple and predictable. Advanced users can inspect logs if they suspect hook issues.

---

## 8. Testing plan

### 8.1. Config and deserialization tests

- Extend existing config tests in `core/src/config/mod.rs` and `core/src/config/types.rs`:
  - Add tests that:
    - Define a `[projects."/some/path".tui]` block with `pre_message_hook`.
    - Deserialize into `ConfigToml` and ensure `ProjectConfig.tui.pre_message_hook` is populated.
    - Verify that `Config::load_with_cli_overrides` sets `Config.active_project.tui.pre_message_hook` correctly based on `cwd`.

### 8.2. Runner unit tests (TUI helper)

- Add tests for `run_pre_message_hook` in the TUI crate:
  - Successful transform:
    - Use a small helper script (or a test executable) that echos the input with a fixed suffix.
    - Verify that the returned text matches the expected transform.
  - Empty output:
    - Script returns exit code `0` but writes nothing.
    - Verify that the original text is returned.
  - Non‑zero exit:
    - Script exits with code `1`.
    - Verify that the original text is returned and that a warning is logged (where feasible).
  - Timeout:
    - Script sleeps longer than 1 second.
    - Verify that the original text is returned and a timeout is logged.

### 8.3. ChatWidget behavior tests

- Add tests in `tui/src/chatwidget/tests.rs` that:
  - Construct a `ChatWidget` with a `Config` whose `active_project.tui.pre_message_hook` is set to a known helper script.
  - Simulate submitting a message (e.g. via `queue_user_message` + `maybe_send_next_queued_input` or by calling `submit_user_message` directly).
  - Verify that:
    - The resulting `Op::UserInput` (captured via the `codex_op_tx` test channel) uses the transformed text.
    - `Op::AddToHistory` uses the transformed text.
    - The history cell (user prompt) shows the transformed text.
  - Also verify:
    - Messages starting with `!` bypass the hook and behave exactly as before.
    - Messages with images but no text still send as `LocalImage` inputs and are unaffected by the hook.

---

## 9. Future extensions (non‑blocking)

This design keeps implementation simple while leaving room for future enhancements:

- **Post‑message hooks**:
  - Add a `post_message_hook` field to `ProjectTuiConfig`.
  - Apply it to agent responses before display, or as a side‑effect‑only hook.
  - For streaming responses, consider line‑buffered or chunk‑buffered hooks.
- **Multiple hooks**:
  - Evolve `pre_message_hook: Option<String>` into `pre_message_hooks: Option<Vec<String>>`.
  - Chain them in order, feeding the output of one into the next.
- **Richer context**:
  - Pass additional context to hooks via environment variables:
    - Current model name.
    - Conversation ID.
    - CWD (already known).
- **Async execution**:
  - Replace the blocking `std::process::Command` with `tokio::process::Command` and run hooks on a dedicated task, preserving the 1‑second timeout.

These can be added incrementally without changing the core contract of “text in, text out, fail‑open”.

