mod ai;
mod popup;
mod typer;

use rdev::{listen, EventType, Key};
use std::collections::HashSet;
use std::io::Write;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::time::Duration;
use typer::SUPPRESS;
use windows_sys::Win32::Foundation::{CloseHandle, HWND, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Console::GetConsoleWindow;
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
    TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, SetForegroundWindow, ShowWindow, SW_HIDE, SW_RESTORE,
};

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

/// True when our parent process is explorer.exe, i.e. we were launched by
/// double-clicking (so the console window is ours alone and safe to hide).
fn launched_from_explorer() -> bool {
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snapshot == INVALID_HANDLE_VALUE {
            return false;
        }
        let my_pid = std::process::id();
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut parent_pid: u32 = 0;
        if Process32FirstW(snapshot, &mut entry) != 0 {
            loop {
                if entry.th32ProcessID == my_pid {
                    parent_pid = entry.th32ParentProcessID;
                    break;
                }
                if Process32NextW(snapshot, &mut entry) == 0 {
                    break;
                }
            }
        }
        let mut is_explorer = false;
        if parent_pid != 0 {
            entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
            if Process32FirstW(snapshot, &mut entry) != 0 {
                loop {
                    if entry.th32ProcessID == parent_pid {
                        let end = entry
                            .szExeFile
                            .iter()
                            .position(|&c| c == 0)
                            .unwrap_or(entry.szExeFile.len());
                        let name = String::from_utf16_lossy(&entry.szExeFile[..end]);
                        is_explorer = name.eq_ignore_ascii_case("explorer.exe");
                        break;
                    }
                    if Process32NextW(snapshot, &mut entry) == 0 {
                        break;
                    }
                }
            }
        }
        CloseHandle(snapshot);
        is_explorer
    }
}

/// When double-clicked, the app lives only in the system tray: hide the
/// console. When run from a terminal, leave the console visible for logs.
fn hide_own_console_if_detached() {
    if launched_from_explorer() {
        unsafe {
            let console = GetConsoleWindow();
            if !console.is_null() {
                ShowWindow(console, SW_HIDE);
            }
        }
    }
}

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

fn bring_console_forward() {
    typer::suppressed(|| typer::alt_tap());
    unsafe {
        let console = GetConsoleWindow();
        if !console.is_null() {
            ShowWindow(console, SW_RESTORE);
            SetForegroundWindow(console);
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
    println!();
    println!("[grammar AI] {} suggestion{} — pick one:", variants.len(), if variants.len() == 1 { "" } else { "s" });
    for (i, v) in variants.iter().enumerate() {
        println!("  {}. [{}]", i + 1, v.label);
        for line in v.text.lines() {
            println!("     {}", line);
        }
        if v.text.is_empty() {
            println!("     (empty)");
        }
    }
    println!("Click a variant in the menu at your text, press 1-{}, or Ctrl+Alt+<number>.", variants.len());
    println!("Press Esc / Ctrl+Alt+0 to cancel. Nothing changes until you pick.");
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
        println!("[grammar AI] there is no suggestion {}.", idx + 1);
        state.pending = Some(pending);
        return;
    }
    let chosen = pending.variants[idx].clone();
    restore_foreground(pending.target);
    paste_and_restore_clipboard(&chosen.text, &pending.old_clipboard);
    state.fixes += 1;
    println!("[grammar AI] used suggestion {} [{}].", idx + 1, chosen.label);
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
        println!("[grammar AI] cancelled — nothing was changed.");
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
            println!("[grammar] clipboard unavailable: {}", e);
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
            println!("[grammar AI] nothing selected to fix — select/highlight text first (or use Ctrl+Shift+A for all).");
            return;
        }
    };

    if selected.chars().count() > 20_000 {
        println!("[grammar AI] selection is very long ({} chars, max 20000). Nothing was changed.", selected.chars().count());
        return;
    }

    let key = match ai::load_api_key() {
        Some(k) => k,
        None => {
            println!("[grammar AI] no Cerebras API key found — set CEREBRAS_API_KEY or put it in cerebras.key next to the exe. Nothing was changed.");
            return;
        }
    };

    let custom_prompt = ai::load_custom_prompt();
    if !custom_prompt.is_empty() {
        let preview: String = custom_prompt.chars().take(120).collect();
        println!("[grammar AI] custom prompt active: {}", preview);
    }
    println!("[grammar AI] asking {} for suggestions...", ai::model_name());
    match ai::get_variants(&selected, &key) {
        Ok(variants) if !variants.is_empty() => {
            present_variants(state, variants, target, old_clipboard);
        }
        Ok(_) => println!("[grammar AI] AI returned no suggestions. Nothing was changed."),
        Err(e) => println!("[grammar AI] failed ({}). Nothing was changed.", e),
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
    println!("Grammar Anywhere — AI grammar correction for Windows (AI only)");
    println!();
    println!("Usage:");
    println!("  grammar-anywhere                    run in background (default)");
    println!("  grammar-anywhere --fix-ai <text>    AI: show variants, pick a number, print chosen text");
    println!("  grammar-anywhere --popup-test       preview the floating variant menu");
    println!();
    println!("Hotkeys (while running):");
    println!("  Ctrl+Shift+F    AI-fix selected text -> pick a suggestion (last = grammar-only)");
    println!("  Ctrl+Shift+A    AI-fix ALL text in the current field");
    println!("  Ctrl+Alt+1..5   use that AI suggestion");
    println!("  Ctrl+Alt+0/Esc  cancel AI suggestions");
    println!("  Ctrl+Alt+Q      quit");
    println!();
    println!("AI key: set env CEREBRAS_API_KEY, or a cerebras.key file next to the exe.");
    println!("Model: env CEREBRAS_MODEL (default inkling-2-small).");
    println!("Custom prompt: edit custom-prompt.txt next to the exe — applied after the grammar fix.");
    println!("No live/static rules: if the AI call fails, nothing is changed.");
}

fn run_daemon() {
    println!("============================================================");
    println!("  Grammar Anywhere — AI grammar correction (AI only)");
    println!("  Select text anywhere, press Ctrl+Shift+F, then pick");
    println!("  a variant from the floating menu at your text cursor.");
    println!();
    if ai::load_api_key().is_some() {
        println!("  AI is configured ({}).", ai::model_name());
    } else {
        println!("  WARNING: no Cerebras API key found (cerebras.key next to");
        println!("  the exe, or CEREBRAS_API_KEY env var). AI correction is");
        println!("  unavailable until a key is set — nothing will be changed.");
    }
    if !ai::load_custom_prompt().is_empty() {
        println!("  Custom prompt is active (applied after grammar fix).");
    }
    println!();
    println!("  Ctrl+Shift+F   AI-fix selected text (menu at your text)");
    println!("  Ctrl+Shift+A   AI-fix all text in this field");
    println!("  Ctrl+Alt+1..5  use that suggestion    Esc/Ctrl+Alt+0 cancel");
    println!("  Ctrl+Alt+Q     quit");
    println!("============================================================");
    println!("Listening for the AI-fix hotkeys...");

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
            eprintln!("[grammar] keyboard listener error: {:?}", e);
        }
    });
    // Floating variant menu (GUI thread) reports picks back on this channel.
    if popup::spawn(tx.clone()) {
        println!("Variant menu is ready (it appears at your text cursor).");
    } else {
        println!("Variant menu unavailable — pick via console / Ctrl+Alt+1-5 instead.");
    }
    if popup::tray_add() {
        println!("System tray icon is ready (right-click it for options).");
    }
    // Console input: typing a number + Enter picks an AI suggestion.
    std::thread::spawn(move || {
        use std::io::BufRead;
        let stdin = std::io::stdin();
        for line in stdin.lock().lines() {
            match line {
                Ok(l) => {
                    let _ = tx.send(AppEvent::Line(l));
                }
                Err(_) => break,
            }
        }
    });

    // Double-clicked from Explorer -> tray-only (hide the console).
    // Run from a terminal -> keep the console for logs.
    hide_own_console_if_detached();

    let mut st = State::new();
    while let Ok(ev) = rx.recv() {
        match ev {
            AppEvent::TrayStop => {
                popup::tray_remove();
                println!("[grammar] stopped from tray. Total AI fixes this session: {}", st.fixes);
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
                    println!("[grammar AI] type a number, or 0 to cancel.");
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
                    println!("[grammar] quit. Total AI fixes this session: {}", st.fixes);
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
    eprintln!("[grammar] keyboard listener stopped.");
}

/// Preview the floating variant menu with sample suggestions.
fn run_popup_test() {
    let (tx, rx) = mpsc::channel::<AppEvent>();
    if !popup::spawn(tx) {
        eprintln!("Could not create the popup window.");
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
    println!("Showing the menu near your mouse cursor - click a variant or press 1-5 (Esc cancels).");
    let _ = std::io::stdout().flush();
    if !popup::show(variants, foreground_window()) {
        eprintln!("Could not show the popup menu.");
        return;
    }
    match rx.recv_timeout(Duration::from_secs(35)) {
        Ok(AppEvent::GuiPick(i)) => println!("POPUP RESULT: picked suggestion {}", i + 1),
        Ok(AppEvent::GuiCancel) => println!("POPUP RESULT: cancelled"),
        Ok(other) => println!("POPUP RESULT: unexpected {:?}", other),
        Err(mpsc::RecvTimeoutError::Timeout) => println!("POPUP RESULT: timed out"),
        Err(mpsc::RecvTimeoutError::Disconnected) => println!("POPUP RESULT: disconnected"),
    }
}

/// CLI: ask the AI for variants of `text`, let the user pick a number on
/// stdin, print the chosen variant.
fn run_fix_ai(text: &str) {
    let key = match ai::load_api_key() {
        Some(k) => k,
        None => {
            eprintln!("No Cerebras API key found. Set CEREBRAS_API_KEY or create cerebras.key next to the exe.");
            return;
        }
    };
    let custom_prompt = ai::load_custom_prompt();
    if !custom_prompt.is_empty() {
        let preview: String = custom_prompt.chars().take(120).collect();
        println!("Custom prompt active: {}", preview);
    }
    println!("Asking {}...", ai::model_name());
    match ai::get_variants(text, &key) {
        Ok(variants) => {
            for (i, v) in variants.iter().enumerate() {
                println!("{}. [{}] {}", i + 1, v.label, v.text);
            }
            print!("Enter number (0 to cancel): ");
            let _ = std::io::stdout().flush();
            let mut line = String::new();
            let _ = std::io::stdin().read_line(&mut line);
            match line.trim().parse::<usize>() {
                Ok(n) if n >= 1 && n <= variants.len() => {
                    println!("{}", variants[n - 1].text);
                }
                Ok(0) => println!("(cancelled)"),
                _ => eprintln!("Invalid choice."),
            }
        }
        Err(e) => eprintln!("AI error: {}", e),
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--help" || a == "-h") {
        print_help();
        return;
    }
    if args.iter().any(|a| a == "--popup-test") {
        run_popup_test();
        return;
    }
    if let Some(pos) = args.iter().position(|a| a == "--fix-ai") {
        let text = args[pos + 1..].join(" ");
        if text.trim().is_empty() {
            eprintln!("Usage: grammar-anywhere --fix-ai <text to fix>");
        } else {
            run_fix_ai(&text);
        }
        return;
    }
    run_daemon();
}
