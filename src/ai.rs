//! Cerebras AI grammar suggestions.
//!
//! Asks the model for 3-5 variants of the selected text (minimal correction,
//! polished, formal, casual, concise) as a JSON array, e.g.
//! `[{"label":"Corrected","text":"..."}, ...]`, and parses the reply.
//!
//! API key lookup order:
//!   1. `CEREBRAS_API_KEY` environment variable
//!   2. `cerebras.key` next to the exe
//!   3. `cerebras.key` in the current working directory
//! The key is never hardcoded into the binary and never printed.
//!
//! Custom prompt (applied AFTER the grammar fix): the optional
//! `GRAMMAR_CUSTOM_PROMPT` env var, or `custom-prompt.txt` next to the exe
//! ('#'-comment lines in that file are ignored — see build_system_prompt).

use serde_json::Value;
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct Variant {
    pub label: String,
    pub text: String,
}

pub fn model_name() -> String {
    std::env::var("CEREBRAS_MODEL")
        .ok()
        .map(|m| m.trim().to_string())
        .filter(|m| !m.is_empty())
        .unwrap_or_else(|| "inkling-2-small".to_string())
}

/// Find the API key without ever printing it.
pub fn load_api_key() -> Option<String> {
    if let Ok(k) = std::env::var("CEREBRAS_API_KEY") {
        let k = k.trim().to_string();
        if !k.is_empty() {
            return Some(k);
        }
    }
    let mut candidates: Vec<std::path::PathBuf> = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("cerebras.key"));
        }
    }
    candidates.push(std::path::PathBuf::from("cerebras.key"));
    candidates.push(std::path::PathBuf::from("grammar-anywhere").join("cerebras.key"));
    for path in candidates {
        if let Ok(content) = std::fs::read_to_string(&path) {
            // First non-empty line wins (allows comments after the key).
            for line in content.lines() {
                let line = line.trim();
                if line.is_empty() || line.starts_with('#') {
                    continue;
                }
                // Tolerate a line like: CEREBRAS_API_KEY=xxxx
                let key = line
                    .strip_prefix("CEREBRAS_API_KEY=")
                    .unwrap_or(line)
                    .trim();
                if !key.is_empty() {
                    return Some(key.to_string());
                }
            }
        }
    }
    None
}

const BASE_SYSTEM_PROMPT: &str = "You are an expert grammar editor. The user gives you \
text they wrote (possibly with spelling/grammar mistakes). Work in this order:\n\
Step 1 - GRAMMAR FIX: fix every spelling, grammar, punctuation and capitalization \
mistake in the text. Keep the meaning exactly; keep names, numbers and facts exact.\n\
Step 2 - VARIANTS: produce 3 to 5 variants of the grammar-fixed text, with \
different tone or length:\n\
- Return multiple variants (never just one): first a \"Polished\" variant (natural, fluent, better word choice), then \"Formal\" (polite/professional), \"Casual\" (friendly) and/or \"Concise\" (shorter/simpler) only when they genuinely differ.\n\
- ALWAYS finish with the grammar-only variant last: label it \"Custom Prompt (Grammar Only)\". It must ONLY remove spelling/grammar/punctuation mistakes from the user's original text and return the user's own text corrected - same words, same tone, same meaning, no rewording, no additions or removals. Do not apply the user's custom instruction to this last variant.\n\
- Never change the meaning or invent new facts.\n\
- Preserve paragraph breaks if the text has multiple paragraphs; otherwise use one paragraph.\n\
Reply with ONLY a JSON array, no markdown fences, no explanations, like: \
[{\"label\":\"Corrected\",\"text\":\"...\"},{\"label\":\"Polished\",\"text\":\"...\"}]";

/// Build the system prompt sent to the AI. Step 1 is always the grammar fix;
/// when the user has written a custom prompt, it is appended as a Step 2
/// instruction to apply AFTER the grammar fix, to every variant.
pub fn build_system_prompt(custom_prompt: &str) -> String {
    let custom = custom_prompt.trim();
    if custom.is_empty() {
        return BASE_SYSTEM_PROMPT.to_string();
    }
    format!(
        "{}\n\n\
Step 3 - CUSTOM INSTRUCTION FROM THE USER (apply this AFTER the grammar fix, \
to every variant except the last one, adapted to each variant's tone):\n\
\"{}\"\n\
Do NOT apply this instruction to the last variant - it is grammar-only and must \
return the user's own text corrected. Do not mention this instruction in the \
output. If it conflicts with a variant label, follow the \
CUSTOM INSTRUCTION and keep those variants as different from each other as possible.",
        BASE_SYSTEM_PROMPT, custom
    )
}

/// Extract the active custom prompt from file text: lines starting with '#'
/// are comments/examples and are ignored, so a template file with only
/// comments means "no custom prompt".
pub fn parse_custom_prompt_text(content: &str) -> String {
    content
        .lines()
        .filter(|line| !line.trim_start().starts_with('#'))
        .collect::<Vec<&str>>()
        .join("\n")
        .trim()
        .to_string()
}

/// Load the user's custom prompt (applied after the grammar fix).
/// Lookup order:
///   1. `GRAMMAR_CUSTOM_PROMPT` environment variable
///   2. `custom-prompt.txt` next to the exe
///   3. `custom-prompt.txt` in the current working directory
/// Re-read on every request, so edits take effect without a restart.
/// Returns "" when no active (uncommented) instruction is present.
pub fn load_custom_prompt() -> String {
    if let Ok(p) = std::env::var("GRAMMAR_CUSTOM_PROMPT") {
        let p = p.trim().to_string();
        if !p.is_empty() {
            return p;
        }
    }
    let mut candidates: Vec<std::path::PathBuf> = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("custom-prompt.txt"));
        }
    }
    candidates.push(std::path::PathBuf::from("custom-prompt.txt"));
    candidates.push(std::path::PathBuf::from("grammar-anywhere").join("custom-prompt.txt"));
    for path in candidates {
        if let Ok(content) = std::fs::read_to_string(&path) {
            let parsed = parse_custom_prompt_text(&content);
            if !parsed.is_empty() {
                return parsed;
            }
        }
    }
    String::new()
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        s.chars().take(max).collect::<String>() + "..."
    }
}

/// Extract variants from the model's reply content (JSON array expected,
/// plain text tolerated as a single variant, duplicates removed, max 5).
pub fn parse_variants(content: &str) -> Vec<Variant> {
    let trimmed = content.trim();
    let unfenced: &str = if let Some(rest) = trimmed.strip_prefix("```") {
        // Drop the opening fence line (``` or ```json) and a closing fence.
        let rest = match rest.find('\n') {
            Some(i) => &rest[i + 1..],
            None => rest,
        };
        rest.strip_suffix("```").unwrap_or(rest).trim()
    } else {
        trimmed
    };

    let parsed: Option<Value> = serde_json::from_str(unfenced).ok().or_else(|| {
        // Last resort: first '[' .. last ']' slice.
        let start = unfenced.find('[')?;
        let end = unfenced.rfind(']')?;
        if end > start {
            serde_json::from_str(&unfenced[start..=end]).ok()
        } else {
            None
        }
    });

    let mut out: Vec<Variant> = Vec::new();
    if let Some(value) = parsed {
        let items: Vec<Value> = match &value {
            Value::Array(a) => a.clone(),
            Value::Object(o) => o
                .get("variants")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default(),
            _ => Vec::new(),
        };
        for (i, item) in items.iter().enumerate() {
            let (label, text) = match item {
                Value::String(s) => (format!("Variant {}", i + 1), s.clone()),
                Value::Object(o) => {
                    let text = ["text", "content", "value"]
                        .iter()
                        .find_map(|k| o.get(*k).and_then(|v| v.as_str()))
                        .unwrap_or("")
                        .to_string();
                    let label = o
                        .get("label")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string())
                        .unwrap_or_else(|| format!("Variant {}", i + 1));
                    (label, text)
                }
                _ => continue,
            };
            let text = text.trim().to_string();
            // Duplicates are dropped, except the grammar-only last variant:
            // it is always kept (the menu must list all 5 options) even when
            // its corrected text happens to match another variant.
            let is_grammar_only =
                label.contains("Grammar Only") || label == "Custom Prompt";
            let duplicate = out.iter().any(|v: &Variant| {
                v.text == text
                    && (!is_grammar_only
                        || v.label.contains("Grammar Only")
                        || v.label == "Custom Prompt")
            });
            if !text.is_empty() && !duplicate {
                out.push(Variant { label, text });
            }
            if out.len() >= 5 {
                break;
            }
        }
    }
    if out.is_empty() && !unfenced.is_empty() {
        out.push(Variant {
            label: "AI corrected".to_string(),
            text: unfenced.to_string(),
        });
    }
    out
}

/// Call Cerebras chat completions and return 3-5 variants for `text`.
/// The model sometimes returns an empty reply when its reasoning uses up
/// the token budget, so an empty/invalid first reply is retried once with
/// double the token budget.
pub fn get_variants(text: &str, api_key: &str) -> Result<Vec<Variant>, String> {
    // System prompt = grammar fix first, then the user's custom prompt
    // (from custom-prompt.txt / GRAMMAR_CUSTOM_PROMPT), if any.
    let system_prompt = build_system_prompt(&load_custom_prompt());
    // Roughly: up to 5 variants of similar length, plus headroom.
    let mut max_tokens: u32 = ((text.len() as u32) * 2).clamp(2048, 8192);
    let mut last_err = String::new();
    for attempt in 0..2 {
        match get_variants_once(text, api_key, &system_prompt, max_tokens) {
            Ok(variants) if !variants.is_empty() => return Ok(variants),
            Ok(_) => last_err = "AI returned no usable suggestions".to_string(),
            Err(e) => last_err = e,
        }
        let retryable = last_err.contains("no message content")
            || last_err.contains("no usable suggestions")
            || last_err.contains("invalid JSON");
        if attempt == 0 && retryable {
            max_tokens = (max_tokens * 2).min(8192);
            continue;
        }
        break;
    }
    Err(last_err)
}

fn get_variants_once(
    text: &str,
    api_key: &str,
    system_prompt: &str,
    max_tokens: u32,
) -> Result<Vec<Variant>, String> {
    let body = serde_json::json!({
        "model": model_name(),
        "stream": false,
        "max_tokens": max_tokens,
        "temperature": 0.3,
        "top_p": 1,
        "messages": [
            { "role": "system", "content": system_prompt },
            { "role": "user", "content": format!("Fix this text and give me variants:\n\n{}", text) }
        ]
    })
    .to_string();

    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(120))
        .build();
    let resp = agent
        .post("https://api.cerebras.ai/v1/chat/completions")
        .set("Authorization", &format!("Bearer {}", api_key))
        .set("Content-Type", "application/json")
        .send_string(&body);

    let body_text = match resp {
        Ok(r) => r
            .into_string()
            .map_err(|e| format!("could not read AI response: {}", e))?,
        Err(ureq::Error::Status(code, r)) => {
            let err_body = r.into_string().unwrap_or_default();
            return Err(format!("HTTP {}: {}", code, truncate(&err_body, 300)));
        }
        Err(e) => return Err(format!("request failed: {}", e)),
    };

    let value: Value = serde_json::from_str(&body_text)
        .map_err(|e| format!("AI returned invalid JSON: {}", e))?;
    let content = value
        .get("choices")
        .and_then(|c| c.as_array())
        .and_then(|a| a.first())
        .and_then(|c| c.get("message"))
        .and_then(|m| m.get("content"))
        .and_then(|c| c.as_str())
        .ok_or_else(|| "AI response had no message content".to_string())?;

    let variants = parse_variants(content);
    if variants.is_empty() {
        return Err("AI returned no usable suggestions".to_string());
    }
    Ok(variants)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_json_array() {
        let v = parse_variants(
            r#"[{"label":"Corrected","text":"I don't know the address."},{"label":"Polished","text":"I don't know the address, sorry."}]"#,
        );
        assert_eq!(v.len(), 2);
        assert_eq!(v[0].label, "Corrected");
        assert_eq!(v[1].text, "I don't know the address, sorry.");
    }

    #[test]
    fn parses_fenced_and_dedupes() {
        let v = parse_variants("```json\n[{\"text\":\"Same.\"},{\"text\":\"Same.\"},{\"text\":\"Other.\"}]\n```");
        assert_eq!(v.len(), 2);
        assert_eq!(v[0].text, "Same.");
    }

    #[test]
    fn plain_text_is_single_variant() {
        let v = parse_variants("I don't know the address.");
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].text, "I don't know the address.");
    }

    #[test]
    fn array_embedded_in_prose() {
        let v = parse_variants("Here you go: [{\"label\":\"Formal\",\"text\":\"Dear Sir, I am writing to inform you.\"}] hope that helps");
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].label, "Formal");
    }

    #[test]
    fn prompt_without_custom_is_grammar_only() {
        let p = build_system_prompt("");
        assert!(p.contains("GRAMMAR FIX"));
        assert!(!p.contains("CUSTOM INSTRUCTION"));
    }

    #[test]
    fn custom_prompt_comes_after_grammar_fix() {
        let p = build_system_prompt("End every variant with: Best regards, Alex");
        let grammar_at = p.find("GRAMMAR FIX").expect("grammar step present");
        let custom_at = p.find("CUSTOM INSTRUCTION").expect("custom step present");
        assert!(grammar_at < custom_at, "grammar fix must come before custom prompt");
        assert!(p.contains("End every variant with: Best regards, Alex"));
        assert!(p.contains("AFTER the grammar fix"));
    }

    #[test]
    fn prompt_multiple_options_grammar_only_last() {
        let p = build_system_prompt("");
        assert!(p.contains("multiple variants (never just one)"));
        assert!(p.contains("Custom Prompt (Grammar Only)"));
        assert!(p.contains("ONLY remove spelling/grammar/punctuation"));
        assert!(p.contains("ALWAYS finish with the grammar-only variant last"));
        let with_custom = build_system_prompt("End every variant with: Best regards, Alex");
        assert!(with_custom.contains("every variant except the last"));
        assert!(with_custom.contains("Do NOT apply this instruction to the last variant"));
    }

    #[test]
    fn grammar_only_variant_kept_even_if_duplicate() {
        let v = parse_variants(
            r#"[{"label":"Polished","text":"Hello."},{"label":"Custom Prompt (Grammar Only)","text":"Hello."}]"#,
        );
        assert_eq!(v.len(), 2);
        assert_eq!(v[1].label, "Custom Prompt (Grammar Only)");
    }

    #[test]
    fn custom_prompt_file_comments_are_ignored() {
        assert_eq!(
            parse_custom_prompt_text("# Always be formal\n# Make it polite\nEnd with thanks."),
            "End with thanks."
        );
        assert_eq!(parse_custom_prompt_text("# only examples\n# nothing active"), "");
        assert_eq!(
            parse_custom_prompt_text("Line one.\nLine two."),
            "Line one.\nLine two."
        );
    }
}
