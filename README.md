# Grammar Anywhere (Rust) — AI only

A small Windows background app that fixes grammar with **AI only**
(Cerebras). There is no live as-you-type autocorrect and no built-in
static rules: nothing is ever changed unless you select text, press the
hotkey, and pick one of the AI suggestions yourself. If the AI call
fails (no key / network error), nothing is changed and the error is
shown in the console.

## Run it

Double-click **`GrammarAnywhere.exe`** in the `Default Project` folder
(or `Run GrammarAnywhere.bat`). The binary is a GUI-subsystem tray app,
so **no console window is ever created on launch** — it goes straight
to the **system tray** with a one-time balloon: *"Grammar Anywhere is
running in the system tray"*. Logs are kept in `grammar.log` next to
the exe; tray **Show Console** opens a separate log-viewer window
(a child process tailing `grammar.log`), and closing that window does
**not** quit the app — it only exits via tray **Stop** (or `Ctrl+Alt+Q`).
When run
from a terminal, the CLI modes (`--fix-ai`, `--popup-test`) still work
through the inherited terminal handles.

## System tray

- **Hover** the tray icon: tooltip shows it is running
- **Left-click** the tray icon: brings the console window back
- **Right-click** the tray icon for the menu:
  - `Running - AI grammar correction` (status, shown greyed)
  - `Fix Selected Text (AI)` — same as `Ctrl+Shift+F`
  - `Show Console`
  - `Stop` — removes the tray icon and quits the app (same as `Ctrl+Alt+Q`)

## How to fix text

1. In any app (browser, Word, WhatsApp, email, Notepad...), select /
   highlight the text you want fixed.
2. Press `Ctrl+Shift+F` (or `Ctrl+Shift+A` to fix the whole field).
3. The AI (`inkling-2-small`) returns multiple variants, and a floating menu
   appears right at your text cursor, e.g.:

   ```
   1. [Polished]  I don't know the address — could you send it to me by tomorrow?
   2. [Formal]    I don't have the address. Could you please send it to me by tomorrow?
   3. [Casual]    Hey, I don't know the address — can you send it over by tomorrow?
   4. [Concise]   I don't have the address — can you send it by tomorrow?
   5. [Custom Prompt (Grammar Only)] I don't know the address, can you send me it by tomorrow?
   ```

   (The menu lists however many variants genuinely differ for your text;
   the Custom Prompt (Grammar Only) option is always last.)

4. Pick one: **click** it in the menu, press `1`–`5`, use `↑`/`↓` +
   Enter, or press `Ctrl+Alt+<number>` from anywhere. `Esc` or clicking
   away cancels. The picked version is pasted into the app you selected
   from, replacing your original text. Your previous clipboard contents
   are restored afterwards. (Fallback: the variants are also printed in
   the console — type the number there + Enter.)

## Hotkeys

| Keys | Action |
|---|---|
| `Ctrl+Shift+F` | **AI**: fix selected text → menu of suggestions (last = grammar-only) |
| `Ctrl+Shift+A` | **AI**: fix **all** text in the current field or app |
| `1`–`5` / `↑` `↓` + Enter | Pick a suggestion in the open menu |
| `Ctrl+Alt+1` … `Ctrl+Alt+5` | Use that AI suggestion from anywhere |
| `Esc` / `Ctrl+Alt+0` | Cancel suggestions (nothing changed) |
| `Ctrl+Alt+Q` | Quit |

The menu closes itself after 30 seconds if ignored. Preview it anytime
with `GrammarAnywhere.exe --popup-test`.

## API key

Your Cerebras key lives in `cerebras.key` next to `GrammarAnywhere.exe`
(treat that file as a password — don't share it). You can also set the
environment variables `CEREBRAS_API_KEY` and optionally `CEREBRAS_MODEL`
(default `inkling-2-small`). AI mode needs internet access. If the key
is missing or the request fails, the app reports the error and changes
nothing. Tip: if a key is ever leaked, generate a new one at Cerebras
and replace the line in `cerebras.key`.

**Personal builds with the key embedded (optional):** `build.rs` embeds
the key from `cerebras.key` into the binary at build time as a fallback,
so your own copy of the exe works anywhere without carrying the key
file. Priority is: `CEREBRAS_API_KEY` env var → runtime `cerebras.key`
file → embedded key. An exe with an embedded key contains the key in
plain sight (anyone can extract it from the binary) — keep that exe
private, never upload or share it. For a public, key-free build (e.g. a
GitHub release asset), build with a "none" override first:
`$env:GRAMMAR_EMBED_KEY="none"; cargo build --release`.

## Custom prompt (your own instruction)

The menu lists multiple options — however many variants genuinely
differ for your text. The **last option is always Custom Prompt
(Grammar Only)**: it only removes grammar mistakes and returns your
own text corrected — same words and meaning, no rewording and no
custom instruction. After fixing grammar mistakes, the AI applies
**your** custom instruction to every option except that last one.
Edit `custom-prompt.txt` next to
`GrammarAnywhere.exe`, save the file, and your next fix uses it — no
restart or rebuild needed. Lines starting with `#` are comments/examples
and are ignored, so the shipped file (all examples commented) means
"no custom instruction" until you uncomment or write your own line, e.g.:

```
Always end every message with: Thank you
Make my text polite and professional
Add a greeting at the start
```

The console prints `custom prompt active: ...` whenever one is being
applied, so you can see it's working. You can also set the
`GRAMMAR_CUSTOM_PROMPT` environment variable instead of the file.

## Command line

```powershell
.\GrammarAnywhere.exe --fix-ai "i dont no teh adress, can u send it by tommorow"
# Asking inkling-2-small...
# 1. [Corrected] I don't know the address, can you send it by tomorrow?
# 2. [Polished]  ...
# Enter number (0 to cancel): 1
# I don't know the address, can you send it by tomorrow?

.\GrammarAnywhere.exe --popup-test   # preview the floating menu
```

## Optional: start automatically with Windows

1. Press `Win+R`, type `shell:startup`, Enter.
2. Copy a shortcut to `GrammarAnywhere.exe` into that folder.

To remove it later, just delete that shortcut.

## Build from source

Rust is installed at `%USERPROFILE%\.cargo\bin` but may not be on your
`PATH`. In PowerShell:

```powershell
cd "C:\Users\Administrator\Documents\Default Project\grammar-anywhere"
$env:PATH = "$env:USERPROFILE\.cargo\bin;" + $env:PATH
cargo test            # AI-response parsing + menu wrapping tests
cargo build --release # -> target\release\grammar-anywhere.exe
```

## Project layout

```
src/main.rs     global hotkeys, copy-selection, AI flow, menu/console picking
src/ai.rs       Cerebras API client, variant JSON parsing (with tests)
src/popup.rs    floating variant menu window at the caret/cursor (with tests)
src/typer.rs    simulating Ctrl+C / Ctrl+V / Alt-tap keystrokes
cerebras.key    your Cerebras API key (private — keep out of git/sharing)
custom-prompt.txt  your custom instruction, applied after grammar fixing
```

## Uninstall

Press `Ctrl+Alt+Q` (or close the console window), then delete
`GrammarAnywhere.exe` and the `grammar-anywhere` folder.
