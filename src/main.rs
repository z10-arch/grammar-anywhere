#![windows_subsystem = "windows"]

mod ai;
mod popup;
mod typer;

use rdev::{listen, EventType, Key};
use std::collections::HashSet;
use std::io::Write;
use std::sync::atomic::Ordering;
use std::sync::{mpsc, OnceLock};
use std::time::Duration;
use typer::SUPPRESS;
use windows_sys::core::PCWSTR;
use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, HWND};
use windows_sys::Win32::System::Console::{
    AllocConsole, GetConsoleWindow, SetConsoleTitleW,
};
use windows_sys::Win32::System::Threading::{
    CreateMutexW, GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, SetForegroundWindow,
};

/// Path of grammar.log next to the exe (mirrors console logs).
fn log_file_path() -> Option<std::path::PathBuf> {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("grammar.log")))
}

/// Log a line without ever panicking: appends to grammar.log next to the
/// exe and, if a console is currently attached, writes there too via a
/// freshly opened CONOUT$ handle. (std's cached stdout handle may be
/// invalid after the console was freed/closed, and println! would panic
/// on the failed write — so daemon logging must ignore write errors.)
fn log_line(args: std::fmt::Arguments<'_>) {
    let line = format!("{}", args);
    if let Some(path) = log_file_path() {
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
            let _ = writeln!(f, "{}", line);
        }
    }
    unsafe {
        if !GetConsoleWindow().is_null() {
            if let Ok(mut f) = std::fs::OpenOptions::new().write(true).open("CONOUT$") {
                let _ = writeln!(f, "{}", line);
            }
        }
    }
}

macro_rules! logln {
    () => {};
    ($($arg:tt)*) => {{
        log_line(format_args!($($arg)*));
    }};
}

// NOTE: no console control handler is installed in the main process.
// Windows terminates a process when its attached console is closed
// (CTRL_CLOSE_EVENT handlers only get cleanup time), so the main tray
// process must never own a console: "Show Console" spawns a separate
// --log-viewer process that owns the window instead (see run_log_viewer).

/// Read lines from CONIN$ (works for an inherited terminal console and
/// for a console created later via AllocConsole) and forward them.
fn spawn_console_input(tx: mpsc::Sender<AppEvent>) {
    std::thread::spawn(move || {
        use std::io::BufRead as _;
        if let Ok(file) = std::fs::OpenOptions::new().read(true).open("CONIN$") {
            for line in std::io::BufReader::new(file).lines() {
                match line {
                    Ok(l) => {
                        let _ = tx.send(AppEvent::Line(l));
                    }
                    Err(_) => break,
                }
            }
        }
    });
}

struct Pending {
    variants: Vec<ai::Variant>,
    target: usize, // HWND of the app the text was selected in
    old_clipboard: Option<String>,
}

struct State {
    held: HashSet<Key>,
    fired: HashSet<Key>, // hotkeys already triggered for this physical press
    fixes: u64,
    pending: Option<Pending>,
}

impl State {
    fn new() -> Self {
        State {
            held: HashSet::new(),
            fired: HashSet::new(),
            fixes: 0,
            pending: None,
        }
    }
    fn ctrl_held(&self) -> bool {
        self.held.contains(&Key::ControlLeft) || self.held.contains(&Key::ControlRight)
    }
    fn alt_held(&self) -> bool {
        self.held.contains(&Key::Alt) || self.held.contains(&Key::AltGr)
    }
    fn shift_held(&self) -> bool {
        self.held.contains(&Key::ShiftLeft) || self.held.contains(&Key::ShiftRight)
    }
}

fn digit_char(k: Key) -> Option<char> {
    Some(match k {
        Key::Num0 => '0',
        Key::Num1 => '1',
        Key::Num2 => '2',
        Key::Num3 => '3',
        Key::Num4 => '4',
        Key::Num5 => '5',
        Key::Num6 => '6',
        Key::Num7 => '7',
        Key::Num8 => '8',
        Key::Num9 => '9',
        _ => return None,
    })
}

fn foreground_window() -> usize {
    unsafe { GetForegroundWindow() as usize }
}

// No console is allocated on a normal launch: the binary is a GUI
// subsystem app (see crate attribute above), so it starts tray-only.
// If launched from a terminal it inherits that console; "Show Console"
// in the tray allocates a fresh one when there is none.

fn restore_foreground(hwnd: usize) {
    if hwnd == 0 {
        return;
    }
    // A lone Alt tap first: it gives us the rights to move focus.
    typer::suppressed(|| typer::alt_tap());
    unsafe {
        SetForegroundWindow(hwnd as HWND);
    }
    std::thread::sleep(Duration::from_millis(140));
}

static LOG_VIEWER: OnceLock<std::sync::Mutex<Option<std::process::Child>>> = OnceLock::new();

/// "Show Console": spawn a separate --log-viewer process that owns its
/// own console window and tails grammar.log. Closing that window ends
/// only the viewer — the main tray process has no console attached, so
/// it can only be stopped from the tray Stop item (or Ctrl+Alt+Q).
fn bring_console_forward() {
    let viewer = LOG_VIEWER.get_or_init(|| std::sync::Mutex::new(None));
    if let Ok(mut guard) = viewer.lock() {
        let alive = matches!(guard.as_mut().map(|c| c.try_wait()), Some(Ok(None)));
        if !alive {
            if let Ok(exe) = std::env::current_exe() {
                let spawned = std::process::Command::new(exe)
                    .arg("--log-viewer")
                    .env("GRAMMAR_VIEWER_PARENT", std::process::id().to_string())
                    .spawn();
                if let Ok(child) = spawned {
                    *guard = Some(child);
                }
            }
        }
    }
    std::thread::sleep(Duration::from_millis(80));
}

/// Paste `text`, then put the user's previous clipboard contents back.
fn paste_and_restore_clipboard(text: &str, old_clipboard: &Option<String>) {
    use arboard::Clipboard;
    if let Ok(mut cb) = Clipboard::new() {
        typer::suppressed(|| {
            let _ = cb.set_text(text);
            typer::ctrl_key(Key::KeyV);
        });
        std::thread::sleep(Duration::from_millis(140));
        if let Some(old) = old_clipboard {
            let _ = cb.set_text(old);
        }
    }
}

/// Show the AI variants in the floating menu at the text cursor
/// (console listing kept as a fallback). Nothing is pasted until the
/// user picks one.
fn present_variants(state: &mut State, variants: Vec<ai::Variant>, target: usize, old_clipboard: Option<String>) {
    logln!();
    logln!("[grammar AI] {} suggestion{} — pick one:", variants.len(), if variants.len() == 1 { "" } else { "s" });
    for (i, v) in variants.iter().enumerate() {
        logln!("  {}. [{}]", i + 1, v.label);
        for line in v.text.lines() {
            logln!("     {}", line);
        }
        if v.text.is_empty() {
            logln!("     (empty)");
        }
    }
    logln!("Click a variant in the menu at your text, press 1-{}, or Ctrl+Alt+<number>.", variants.len());
    logln!("Press Esc / Ctrl+Alt+0 to cancel. Nothing changes until you pick.");
    let _ = std::io::stdout().flush();
    let variants_for_menu = variants.clone();
    state.pending = Some(Pending {
        variants,
        target,
        old_clipboard,
    });
    // Primary UI: floating menu right at the caret. Fallback: console.
    if !popup::show(variants_for_menu, target) {
        bring_console_forward();
    }
}

fn apply_pending(state: &mut State, idx: usize) {
    let pending = match state.pending.take() {
        Some(p) => p,
        None => return,
    };
    if idx >= pending.variants.len() {
        logln!("[grammar AI] there is no suggestion {}.", idx + 1);
        state.pending = Some(pending);
        return;
    }
    let chosen = pending.variants[idx].clone();
    restore_foreground(pending.target);
    paste_and_restore_clipboard(&chosen.text, &pending.old_clipboard);
    state.fixes += 1;
    logln!("[grammar AI] used suggestion {} [{}].", idx + 1, chosen.label);
}

fn cancel_pending(state: &mut State) {
    if let Some(pending) = state.pending.take() {
        // Put back whatever was on the clipboard before we copied the selection.
        if let Some(old) = &pending.old_clipboard {
            if let Ok(mut cb) = arboard::Clipboard::new() {
                let _ = cb.set_text(old);
            }
        }
        restore_foreground(pending.target);
        logln!("[grammar AI] cancelled — nothing was changed.");
    }
}

/// Copy the selection (or everything, for select-all), ask the AI for
/// variants, and offer them in the floating menu. AI-only: on any failure
/// (no key, network/API error, too-long text) nothing is changed.
fn fix_clipboard(state: &mut State, select_all: bool) {
    use arboard::Clipboard;
    let target = foreground_window();
    let mut cb = match Clipboard::new() {
        Ok(c) => c,
        Err(e) => {
            logln!("[grammar] clipboard unavailable: {}", e);
            return;
        }
    };
    let old_clipboard = cb.get_text().ok();

    typer::suppressed(|| {
        if select_all {
            typer::ctrl_key(Key::KeyA);
            std::thread::sleep(Duration::from_millis(60));
        }
        typer::ctrl_key(Key::KeyC);
    });
    std::thread::sleep(Duration::from_millis(90));

    let selected = match cb.get_text() {
        Ok(t) if !t.trim().is_empty() => t,
        _ => {
            logln!("[grammar AI] nothing selected to fix — select/highlight text first (or use Ctrl+Shift+A for all).");
            return;
        }
    };

    if selected.chars().count() > 20_000 {
        logln!("[grammar AI] selection is very long ({} chars, max 20000). Nothing was changed.", selected.chars().count());
        return;
    }

    let key = match ai::load_api_key() {
        Some(k) => k,
        None => {
            logln!("[grammar AI] no Cerebras API key found — set CEREBRAS_API_KEY or put it in cerebras.key next to the exe. Nothing was changed.");
            return;
        }
    };

    let custom_prompt = ai::load_custom_prompt();
    if !custom_prompt.is_empty() {
        let preview: String = custom_prompt.chars().take(120).collect();
        logln!("[grammar AI] custom prompt active: {}", preview);
    }
    logln!("[grammar AI] asking {} for suggestions...", ai::model_name());
    match ai::get_variants(&selected, &key) {
        Ok(variants) if !variants.is_empty() => {
            present_variants(state, variants, target, old_clipboard);
        }
        Ok(_) => logln!("[grammar AI] AI returned no suggestions. Nothing was changed."),
        Err(e) => logln!("[grammar AI] failed ({}). Nothing was changed.", e),
    }
}

#[derive(Debug)]
enum AppEvent {
    Key(EventType),
    Line(String),
    GuiPick(usize),
    GuiCancel,
    TrayFix,
    TrayShowConsole,
    TrayStop,
}

fn print_help() {
    logln!("Grammar Anywhere — AI grammar correction for Windows (AI only)");
    logln!();
    logln!("Usage:");
    logln!("  grammar-anywhere                    run in background (default)");
    logln!("  grammar-anywhere --fix-ai <text>    AI: show variants, pick a number, print chosen text");
    logln!("  grammar-anywhere --popup-test       preview the floating variant menu");
    logln!();
    logln!("Hotkeys (while running):");
    logln!("  Ctrl+Shift+F    AI-fix selected text -> pick a suggestion (last = grammar-only)");
    logln!("  Ctrl+Shift+A    AI-fix ALL text in the current field");
    logln!("  Ctrl+Alt+1..5   use that AI suggestion");
    logln!("  Ctrl+Alt+0/Esc  cancel AI suggestions");
    logln!("  Ctrl+Alt+Q      quit");
    logln!();
    logln!("AI key: set env CEREBRAS_API_KEY, or a cerebras.key file next to the exe.");
    logln!("Model: env CEREBRAS_MODEL (default inkling-2-small).");
    logln!("Custom prompt: edit custom-prompt.txt next to the exe — applied after the grammar fix.");
    logln!("No live/static rules: if the AI call fails, nothing is changed.");
}

fn run_daemon() {
    // GUI subsystem: no console is allocated on a normal launch, so the
    // app starts tray-only. Logs go to grammar.log (and to a console
    // allocated later via tray "Show Console").

    // Single instance: a second launch (e.g. double-clicking again)
    // exits quietly instead of adding a duplicate tray icon.
    let _instance_mutex = unsafe {
        let name: Vec<u16> = "Local\\GrammarAnywhereTrayApp\0".encode_utf16().collect();
        let handle = CreateMutexW(std::ptr::null(), 0, name.as_ptr() as PCWSTR);
        if !handle.is_null() && GetLastError() == 183 {
            // ERROR_ALREADY_EXISTS
            std::process::exit(0);
        }
        handle
    };
    logln!("============================================================");
    logln!("  Grammar Anywhere — AI grammar correction (AI only)");
    logln!("  Select text anywhere, press Ctrl+Shift+F, then pick");
    logln!("  a variant from the floating menu at your text cursor.");
    logln!();
    if ai::load_api_key().is_some() {
        logln!("  AI is configured ({}).", ai::model_name());
    } else {
        logln!("  WARNING: no Cerebras API key found (cerebras.key next to");
        logln!("  the exe, or CEREBRAS_API_KEY env var). AI correction is");
        logln!("  unavailable until a key is set — nothing will be changed.");
    }
    if !ai::load_custom_prompt().is_empty() {
        logln!("  Custom prompt is active (applied after grammar fix).");
    }
    logln!();
    logln!("  Ctrl+Shift+F   AI-fix selected text (menu at your text)");
    logln!("  Ctrl+Shift+A   AI-fix all text in this field");
    logln!("  Ctrl+Alt+1..5  use that suggestion    Esc/Ctrl+Alt+0 cancel");
    logln!("  Ctrl+Alt+Q     quit");
    logln!("============================================================");
    logln!("Listening for the AI-fix hotkeys...");

    let (tx, rx) = mpsc::channel::<AppEvent>();
    let tx_keys = tx.clone();
    std::thread::spawn(move || {
        let result = listen(move |event| {
            if SUPPRESS.load(Ordering::Relaxed) {
                return; // our own simulated keys
            }
            match event.event_type {
                EventType::KeyPress(_) | EventType::KeyRelease(_) => {
                    let _ = tx_keys.send(AppEvent::Key(event.event_type));
                }
                _ => {} // ignore mouse / wheel — no channel flooding
            }
        });
        if let Err(e) = result {
            logln!("[grammar] keyboard listener error: {:?}", e);
        }
    });
    // Floating variant menu (GUI thread) reports picks back on this channel.
    if popup::spawn(tx.clone()) {
        logln!("Variant menu is ready (it appears at your text cursor).");
    } else {
        logln!("Variant menu unavailable — pick via console / Ctrl+Alt+1-5 instead.");
    }
    if popup::tray_add() {
        logln!("System tray icon is ready (right-click it for options).");
    }
    // Console input (only when launched from a terminal, where CONIN$
    // exists): typing a number + Enter picks an AI suggestion.
    spawn_console_input(tx.clone());

    let mut st = State::new();
    while let Ok(ev) = rx.recv() {
        match ev {
            AppEvent::TrayStop => {
                popup::tray_remove();
                logln!("[grammar] stopped from tray. Total AI fixes this session: {}", st.fixes);
                std::process::exit(0);
            }
            AppEvent::TrayShowConsole => {
                bring_console_forward();
            }
            AppEvent::TrayFix => {
                let t = popup::last_target();
                if t != 0 {
                    restore_foreground(t);
                }
                fix_clipboard(&mut st, false);
            }
            AppEvent::GuiPick(idx) => {
                apply_pending(&mut st, idx);
                popup::close();
            }
            AppEvent::GuiCancel => {
                cancel_pending(&mut st);
            }
            AppEvent::Line(line) => {
                if st.pending.is_none() {
                    continue;
                }
                let choice = line.trim();
                if choice == "0" || choice.eq_ignore_ascii_case("cancel") || choice.eq_ignore_ascii_case("q") {
                    cancel_pending(&mut st);
                    popup::close();
                } else if let Ok(n) = choice.parse::<usize>() {
                    if n >= 1 {
                        apply_pending(&mut st, n - 1);
                        popup::close();
                    }
                } else if !choice.is_empty() {
                    logln!("[grammar AI] type a number, or 0 to cancel.");
                }
            }
            AppEvent::Key(EventType::KeyRelease(k)) => {
                st.held.remove(&k);
                st.fired.remove(&k);
            }
            AppEvent::Key(EventType::KeyPress(k)) => {
                st.held.insert(k);
                let ctrl = st.ctrl_held();
                let alt = st.alt_held();
                let shift = st.shift_held();

                // --- Hotkeys -------------------------------------------------
                if ctrl && shift && k == Key::KeyF && st.fired.insert(k) {
                    fix_clipboard(&mut st, false);
                    continue;
                }
                if ctrl && shift && k == Key::KeyA && st.fired.insert(k) {
                    fix_clipboard(&mut st, true);
                    continue;
                }
                if ctrl && alt
                    && matches!(k, Key::Num0 | Key::Num1 | Key::Num2 | Key::Num3 | Key::Num4 | Key::Num5)
                    && st.fired.insert(k)
                {
                    if k == Key::Num0 {
                        cancel_pending(&mut st);
                    } else if let Some(d) = digit_char(k) {
                        let n: usize = d.to_digit(10).unwrap_or(0) as usize;
                        if n >= 1 {
                            apply_pending(&mut st, n - 1);
                        }
                    }
                    popup::close();
                    continue;
                }
                if ctrl && alt && k == Key::KeyQ && st.fired.insert(k) {
                    popup::tray_remove();
                    logln!("[grammar] quit. Total AI fixes this session: {}", st.fixes);
                    std::process::exit(0);
                }
                if k == Key::Escape && st.pending.is_some() {
                    cancel_pending(&mut st);
                    popup::close();
                    continue;
                }
                // Everything else (ordinary typing) is ignored: there is
                // no live/static autocorrect anymore, AI fixes are only
                // made from an explicit hotkey + your pick.
            }
            AppEvent::Key(_) => {}
        }
    }
    logln!("[grammar] keyboard listener stopped.");
}

/// Separate viewer process: owns a console window, replays grammar.log
/// and tails new lines. Closing this console ends only this viewer
/// process — the main tray app (which never allocates a console) is
/// unaffected and can only be stopped from the tray.
fn run_log_viewer() {
    unsafe {
        AllocConsole();
        let title: Vec<u16> =
            "Grammar Anywhere - Log (closing this window does not stop the app)\0"
                .encode_utf16()
                .collect();
        SetConsoleTitleW(title.as_ptr() as PCWSTR);
    }
    let Some(path) = log_file_path() else {
        return;
    };
    // If spawned by the tray app, exit when the main process goes away
    // (tray Stop / quit) instead of lingering as an orphan window.
    let parent_pid: Option<u32> = std::env::var("GRAMMAR_VIEWER_PARENT")
        .ok()
        .and_then(|v| v.trim().parse().ok());
    let mut offset: u64 = 0;
    loop {
        if let Some(pid) = parent_pid {
            let alive = unsafe {
                let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
                if h.is_null() {
                    false
                } else {
                    let mut code: u32 = 0;
                    let ok = GetExitCodeProcess(h, &mut code) != 0 && code == 259; // STILL_ACTIVE
                    CloseHandle(h);
                    ok
                }
            };
            if !alive {
                break;
            }
        }
        if let Ok(mut f) = std::fs::File::open(&path) {
            use std::io::{Read as _, Seek as _, SeekFrom};
            if f.seek(SeekFrom::Start(offset)).is_ok() {
                let mut chunk = String::new();
                if f.read_to_string(&mut chunk).is_ok() && !chunk.is_empty() {
                    offset += chunk.len() as u64;
                    print!("{}", chunk);
                    let _ = std::io::stdout().flush();
                }
            }
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Preview the floating variant menu with sample suggestions.
fn run_popup_test() {
    let (tx, rx) = mpsc::channel::<AppEvent>();
    if !popup::spawn(tx) {
        logln!("Could not create the popup window.");
        return;
    }
    let variants = vec![
        ai::Variant {
            label: "Corrected".to_string(),
            text: "I don't know the address, can you send me it by tomorrow?".to_string(),
        },
        ai::Variant {
            label: "Polished".to_string(),
            text: "I don't know the address — could you send it to me by tomorrow?".to_string(),
        },
        ai::Variant {
            label: "Formal".to_string(),
            text: "I don't have the address. Could you please send it to me by tomorrow?".to_string(),
        },
    ];
    logln!("Showing the menu near your mouse cursor - click a variant or press 1-5 (Esc cancels).");
    let _ = std::io::stdout().flush();
    if !popup::show(variants, foreground_window()) {
        logln!("Could not show the popup menu.");
        return;
    }
    match rx.recv_timeout(Duration::from_secs(35)) {
        Ok(AppEvent::GuiPick(i)) => logln!("POPUP RESULT: picked suggestion {}", i + 1),
        Ok(AppEvent::GuiCancel) => logln!("POPUP RESULT: cancelled"),
        Ok(other) => logln!("POPUP RESULT: unexpected {:?}", other),
        Err(mpsc::RecvTimeoutError::Timeout) => logln!("POPUP RESULT: timed out"),
        Err(mpsc::RecvTimeoutError::Disconnected) => logln!("POPUP RESULT: disconnected"),
    }
}

/// CLI: ask the AI for variants of `text`, let the user pick a number on
/// stdin, print the chosen variant.
fn run_fix_ai(text: &str) {
    let key = match ai::load_api_key() {
        Some(k) => k,
        None => {
            logln!("No Cerebras API key found. Set CEREBRAS_API_KEY or create cerebras.key next to the exe.");
            return;
        }
    };
    let custom_prompt = ai::load_custom_prompt();
    if !custom_prompt.is_empty() {
        let preview: String = custom_prompt.chars().take(120).collect();
        logln!("Custom prompt active: {}", preview);
    }
    logln!("Asking {}...", ai::model_name());
    match ai::get_variants(text, &key) {
        Ok(variants) => {
            for (i, v) in variants.iter().enumerate() {
                logln!("{}. [{}] {}", i + 1, v.label, v.text);
            }
            print!("Enter number (0 to cancel): ");
            let _ = std::io::stdout().flush();
            let mut line = String::new();
            let _ = std::io::stdin().read_line(&mut line);
            match line.trim().parse::<usize>() {
                Ok(n) if n >= 1 && n <= variants.len() => {
                    logln!("{}", variants[n - 1].text);
                }
                Ok(0) => logln!("(cancelled)"),
                _ => logln!("Invalid choice."),
            }
        }
        Err(e) => logln!("AI error: {}", e),
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--help" || a == "-h") {
        print_help();
        return;
    }
    if args.iter().any(|a| a == "--log-viewer") {
        run_log_viewer();
        return;
    }
    if args.iter().any(|a| a == "--popup-test") {
        run_popup_test();
        return;
    }
    if let Some(pos) = args.iter().position(|a| a == "--fix-ai") {
        let text = args[pos + 1..].join(" ");
        if text.trim().is_empty() {
            logln!("Usage: grammar-anywhere --fix-ai <text to fix>");
        } else {
            run_fix_ai(&text);
        }
        return;
    }
    run_daemon();
}
