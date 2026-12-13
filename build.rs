//! Build-time key embedding (optional, for personal builds).
//!
//! If a `cerebras.key` file exists next to this script at build time, its
//! key is embedded into the binary as a fallback (used only when neither
//! the `CEREBRAS_API_KEY` env var nor a runtime `cerebras.key` file is
//! present). The key itself is never committed: `cerebras.key` is
//! gitignored, and this script only emits it into `OUT_DIR` (under
//! `target/`, also gitignored).
//!
//! For a public/key-free build, set `GRAMMAR_EMBED_KEY=none` before
//! building: `cargo build --release` then embeds nothing, even if a
//! `cerebras.key` file is present. (A sentinel is needed because an
//! empty PowerShell `$env:VAR=""` assignment deletes the variable.)

use std::path::Path;

fn read_key_file() -> String {
    let Ok(content) = std::fs::read_to_string("cerebras.key") else {
        return String::new();
    };
    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        return line
            .strip_prefix("CEREBRAS_API_KEY=")
            .unwrap_or(line)
            .trim()
            .to_string();
    }
    String::new()
}

fn main() {
    println!("cargo:rerun-if-changed=cerebras.key");
    println!("cargo:rerun-if-env-changed=GRAMMAR_EMBED_KEY");
    let key = match std::env::var("GRAMMAR_EMBED_KEY") {
        // Set explicitly => bypasses the key file. "none"/"off"/"keyless"
        // (or empty, where the OS allows setting it) means: embed nothing.
        Ok(v) => {
            let t = v.trim().to_lowercase();
            if t.is_empty() || t == "none" || t == "off" || t == "keyless" {
                String::new()
            } else {
                v.trim().to_string()
            }
        }
        Err(_) => read_key_file(),
    };
    let content = if key.is_empty() {
        "pub const EMBEDDED_CEREBRAS_KEY: Option<&str> = None;".to_string()
    } else {
        format!(
            "pub const EMBEDDED_CEREBRAS_KEY: Option<&str> = Some({:?});",
            key
        )
    };
    let out_dir = std::env::var("OUT_DIR").expect("OUT_DIR set by cargo");
    std::fs::write(Path::new(&out_dir).join("embedded_key.rs"), content)
        .expect("write embedded_key.rs");
}
