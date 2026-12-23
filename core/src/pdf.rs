//! Local PDF text extraction and mandatory PII/secret redaction algorithm.
//!
//! Extracts text from `.pdf` files via local `pdftotext -layout` (falling back to an in-process
//! Rust PDF stream/operator extractor when `pdftotext` is absent or fails on minimal PDFs),
//! then deterministically runs secret masking, full PII detection (`laertes-pii`), and active
//! privacy policy checks so every sensitive item is masked and counted before reaching any model.

use crate::config::Ctx;
use crate::i18n::{current, pick, Lang};
use flate2::read::ZlibDecoder;
use std::collections::BTreeMap;
use std::io::Read;
use std::path::Path;

/// Largest PDF file read for extraction (20 MiB).
pub const MAX_PDF_BYTES: usize = 20 * 1024 * 1024;

/// Structured outcome of extracting and redacting a PDF document.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PdfRedacted {
    pub text: String,
    pub total_masked: usize,
    pub secret_items: usize,
    pub pii_items: usize,
    pub policy_items: usize,
    pub breakdown: Vec<(String, usize)>,
}

impl PdfRedacted {
    /// Human-readable count summary suitable for CLI, Desktop UI, and model headers.
    pub fn summary_line(&self) -> String {
        let lang = current();
        if self.total_masked == 0 {
            return pick(lang, "0 items redacted (no sensitive data found)", "0 Elemente geschwärzt (keine sensiblen Daten erkannt)", "0 elementos ocultados (sin datos sensibles)").to_string();
        }
        let parts: Vec<String> = self.breakdown.iter().map(|(k, n)| format!("{}: {}", kind_label(k, lang), n)).collect();
        let n = self.total_masked;
        let head = if n == 1 {
            pick(lang, "1 item redacted", "1 Element geschwärzt", "1 elemento ocultado").to_string()
        } else {
            format!("{} {}", n, pick(lang, "items redacted", "Elemente geschwärzt", "elementos ocultados"))
        };
        if parts.is_empty() { head } else { format!("{} ({})", head, parts.join(", ")) }
    }
}

fn kind_label(kind: &str, lang: Lang) -> &str {
    match kind {
        "name" => pick(lang, "names", "Namen", "nombres"),
        "email" => pick(lang, "email", "E-Mail", "correo"),
        "phone" => pick(lang, "phone", "Telefon", "teléfono"),
        "iban" => "IBAN",
        "card" => pick(lang, "credit card", "Kreditkarte", "tarjeta de crédito"),
        "tax_id" => pick(lang, "tax ID", "Steuer-ID", "número fiscal"),
        "svnr" => pick(lang, "social security number", "SVNR", "número de la seguridad social"),
        "id_doc" => pick(lang, "ID card/passport", "Ausweis/Pass", "documento de identidad/pasaporte"),
        "address" => pick(lang, "address", "Adresse", "dirección"),
        "birth_date" => pick(lang, "date of birth", "Geburtsdatum", "fecha de nacimiento"),
        "key" => pick(lang, "API key", "API-Key", "clave de API"),
        "secret" => pick(lang, "secret", "Secret", "secreto"),
        "private key" => pick(lang, "private key", "Private Key", "clave privada"),
        "policy" => pick(lang, "policy rule", "Policy-Regel", "regla de política"),
        other => other,
    }
}

/// True when a file path has `.pdf` extension or bytes start with `%PDF-`.
pub fn is_pdf(path: &Path, bytes: &[u8]) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("pdf"))
        || is_pdf_bytes(bytes)
}

/// True when raw bytes start with the `%PDF-` magic header.
pub fn is_pdf_bytes(bytes: &[u8]) -> bool {
    let trimmed = bytes
        .iter()
        .position(|b| !matches!(b, b' ' | b'\t' | b'\r' | b'\n'))
        .map(|i| &bytes[i..])
        .unwrap_or(bytes);
    trimmed.starts_with(b"%PDF-")
}

/// Extracts text from PDF bytes using `pdftotext -layout` first and a pure-Rust PDF operator fallback second.
pub fn extract_text_from_bytes(bytes: &[u8]) -> Result<String, String> {
    if bytes.is_empty() {
        return Err("the PDF is empty".to_string());
    }
    if bytes.len() > MAX_PDF_BYTES {
        return Err(format!("the PDF exceeds the {} MB limit", MAX_PDF_BYTES / (1024 * 1024)));
    }
    let pdftotext_err = match extract_via_pdftotext(bytes) {
        Ok(text) if !text.trim().is_empty() => return Ok(text),
        Ok(_) => "pdftotext returned empty text".to_string(),
        Err(e) => e,
    };
    let fallback = extract_via_rust_streams(bytes);
    if !fallback.trim().is_empty() {
        return Ok(fallback);
    }
    if pdftotext_err.contains("not installed") {
        Err("the PDF holds no extractable text (pdftotext is not installed and no plain text operators were found)".to_string())
    } else {
        Err(format!("{} (no selectable text found; a scan needs OCR)", pdftotext_err))
    }
}

struct TempPdfCleanup(std::path::PathBuf);
impl Drop for TempPdfCleanup {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn extract_via_pdftotext(bytes: &[u8]) -> Result<String, String> {
    let Some(tool) = crate::config::which("pdftotext") else {
        return Err("pdftotext is not installed".to_string());
    };
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp_dir = crate::platform::tmp_dir();
    let _ = std::fs::create_dir_all(&tmp_dir);
    let path = tmp_dir.join(format!("penelope-pdf-{}-{}.pdf", std::process::id(), stamp));
    let _cleanup = TempPdfCleanup(path.clone());
    std::fs::write(&path, bytes).map_err(|e| format!("the PDF could not be written: {}", e))?;
    let out = std::process::Command::new(tool)
        .arg("-layout")
        .arg(&path)
        .arg("-")
        .output()
        .map_err(|e| format!("pdftotext could not start: {}", e))?;
    if !out.status.success() {
        return Err(format!(
            "pdftotext failed: {}",
            String::from_utf8_lossy(&out.stderr).chars().take(200).collect::<String>()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn extract_via_rust_streams(bytes: &[u8]) -> String {
    let mut chunks: Vec<String> = Vec::new();
    let mut pos = 0usize;
    let stream_tag = b"stream";
    let end_tag = b"endstream";
    let mut found_streams = false;
    while let Some(rel) = find_subslice(&bytes[pos..], stream_tag) {
        let s_start = pos + rel;
        let dict_window_start = s_start.saturating_sub(256);
        let dict_slice = &bytes[dict_window_start..s_start];
        let mut data_start = s_start + stream_tag.len();
        if bytes.get(data_start) == Some(&b'\r') {
            data_start += 1;
        }
        if bytes.get(data_start) == Some(&b'\n') {
            data_start += 1;
        } else {
            pos = s_start + stream_tag.len();
            continue;
        }
        let Some(end_rel) = find_subslice(&bytes[data_start..], end_tag) else {
            break;
        };
        let raw_stream = &bytes[data_start..data_start + end_rel];
        found_streams = true;
        let is_flate = find_subslice(dict_slice, b"FlateDecode").is_some();
        let decoded = if is_flate {
            let decoder = ZlibDecoder::new(raw_stream);
            let mut out = Vec::new();
            let _ = decoder.take((MAX_PDF_BYTES / 2) as u64).read_to_end(&mut out);
            out
        } else {
            raw_stream.to_vec()
        };
        let text = parse_pdf_text_operators(&decoded);
        if !text.trim().is_empty() {
            chunks.push(text);
        }
        pos = data_start + end_rel + end_tag.len();
    }
    if chunks.is_empty() && !found_streams {
        let text = parse_pdf_text_operators(bytes);
        if !text.trim().is_empty() {
            chunks.push(text);
        }
    }
    chunks.join("\n")
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn parse_pdf_text_operators(buf: &[u8]) -> String {
    let mut lines: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut i = 0usize;
    while i < buf.len() {
        if buf[i] == b'(' {
            if let Some((decoded, next_i)) = parse_pdf_literal_string(buf, i + 1) {
                // Confirm it is followed closely by Tj, TJ, ' or "
                let mut k = next_i;
                while k < buf.len() && matches!(buf[k], b' ' | b'\t' | b'\r' | b'\n') {
                    k += 1;
                }
                let next_is_tj = buf[k..].starts_with(b"Tj")
                    || buf[k..].starts_with(b"TJ")
                    || buf.get(k) == Some(&b'\'')
                    || buf.get(k) == Some(&b'"');
                let inside_array = buf[next_i..].iter().take(256).any(|&b| b == b']')
                    && find_subslice(&buf[next_i..buf.len().min(next_i + 512)], b"TJ").is_some();
                if next_is_tj || inside_array {
                    current.push_str(&decoded);
                }
                i = next_i;
                continue;
            }
        }
        if buf[i..].starts_with(b"T*") || buf[i..].starts_with(b"Td") || buf[i..].starts_with(b"TD") {
            let trimmed = current.trim_end();
            if !trimmed.is_empty() {
                lines.push(trimmed.to_string());
                current.clear();
            }
        }
        i += 1;
    }
    let trimmed = current.trim();
    if !trimmed.is_empty() {
        lines.push(trimmed.to_string());
    }
    lines.join("\n")
}

fn parse_pdf_literal_string(buf: &[u8], mut i: usize) -> Option<(String, usize)> {
    let mut out = String::new();
    let mut depth = 1usize;
    while i < buf.len() {
        let b = buf[i];
        i += 1;
        match b {
            b'\\' if i < buf.len() => {
                let esc = buf[i];
                i += 1;
                match esc {
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'b' | b'f' => out.push(' '),
                    b'(' | b')' | b'\\' => out.push(esc as char),
                    b'0'..=b'7' => {
                        let mut val = (esc - b'0') as u8;
                        for _ in 0..2 {
                            if let Some(&d @ b'0'..=b'7') = buf.get(i) {
                                val = val.saturating_mul(8).saturating_add(d - b'0');
                                i += 1;
                            } else {
                                break;
                            }
                        }
                        out.push(val as char);
                    }
                    other => out.push(other as char),
                }
            }
            b'(' => {
                depth += 1;
                out.push('(');
            }
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return Some((out, i));
                }
                out.push(')');
            }
            other => {
                if other >= 0x20 || matches!(other, b'\n' | b'\r' | b'\t') {
                    out.push(other as char);
                }
            }
        }
    }
    None
}

fn count_masked_tags(text: &str) -> BTreeMap<String, usize> {
    let mut map = BTreeMap::new();
    let mut rest = text;
    while let Some(pos) = rest.find("[masked:") {
        let after = &rest[pos + 8..];
        if let Some(end) = after.find(']') {
            let kind = after[..end].trim();
            if !kind.is_empty() && kind.len() <= 32 {
                *map.entry(kind.to_string()).or_insert(0) += 1;
            }
            rest = &after[end + 1..];
        } else {
            break;
        }
    }
    map
}

/// Runs mandatory secrets masking + full PII redaction + active privacy policy checks on extracted PDF text.
/// Always runs BOTH secrets and deterministic PII detection even under default `"privacy": "rules"` so PDF files
/// never leave unredacted personal data before hitting an LLM or memory store, and returns exact per-category counts.
pub fn redact_pdf_text(ctx: &Ctx, raw_text: &str) -> Result<PdfRedacted, String> {
    crate::policy::check(ctx, raw_text)?;
    let (after_secrets, secret_items) = crate::privacy::mask(raw_text);
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    // Count secret/key/private-key tags already inserted into `after_secrets` before potentially moving `after_secrets`.
    let before_tags = count_masked_tags(raw_text);
    let after_secret_tags = count_masked_tags(&after_secrets);
    for (k, v) in after_secret_tags {
        let prev = before_tags.get(&k).copied().unwrap_or(0);
        if v > prev {
            *counts.entry(k).or_insert(0) += v - prev;
        }
    }

    let spans = crate::pii::spans(&after_secrets);
    let (after_pii, pii_items) = if !spans.is_empty() {
        for s in &spans {
            *counts.entry(s.kind.to_string()).or_insert(0) += 1;
        }
        crate::pii::mask(&after_secrets)
    } else {
        (after_secrets, 0)
    };

    let (mut redacted, policy_items) = crate::policy::rewrite(ctx, &after_pii)?;
    if policy_items > 0 {
        *counts.entry("policy".to_string()).or_insert(0) += policy_items;
    }

    let mut extra_filter_items = 0usize;
    let spans_assist_on = crate::policy::assist(ctx).is_some();
    if let Some(model) = crate::route::model_for(ctx, "filter").cloned().filter(|_| !spans_assist_on) {
        if model["model"].is_string() && crate::crew::family_of(&model).is_none() {
            if let Ok((more, n)) = crate::privacy::model_redact(ctx, &model, &redacted) {
                if n > 0 {
                    redacted = more;
                    extra_filter_items += n;
                    *counts.entry("filter".to_string()).or_insert(0) += n;
                }
            }
        }
    }
    if let Some(cfg) = crate::policy::assist(ctx) {
        match crate::route::model_for(ctx, "filter").filter(|m| m["model"].is_string() && crate::crew::family_of(m).is_none()) {
            Some(model) => match crate::spans::assist(ctx, model, &cfg, &redacted) {
                Ok(o) => {
                    if o.masked > 0 {
                        redacted = o.text;
                        extra_filter_items += o.masked;
                        *counts.entry("assist".to_string()).or_insert(0) += o.masked;
                    }
                }
                Err(e) if cfg.on_failure == crate::spans::OnFailure::Block => {
                    return Err(format!("NOT read. PDF privacy span assist blocked: {}", e));
                }
                Err(_) => {}
            },
            None if cfg.on_failure == crate::spans::OnFailure::Block => {
                return Err("NOT read. PDF privacy span assist blocked: no configured filter model for on_failure=block.".into());
            }
            None => {}
        }
    }

    let total_masked = secret_items + pii_items + policy_items + extra_filter_items;
    let mut breakdown: Vec<(String, usize)> = counts.into_iter().collect();
    breakdown.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    Ok(PdfRedacted {
        text: redacted,
        total_masked,
        secret_items,
        pii_items,
        policy_items: policy_items + extra_filter_items,
        breakdown,
    })
}

/// Reads and redacts a local PDF file from bytes, recording the count into `stats.json`.
pub fn read_and_redact_bytes(ctx: &Ctx, bytes: &[u8]) -> Result<PdfRedacted, String> {
    let raw = extract_text_from_bytes(bytes)?;
    let res = redact_pdf_text(ctx, &raw)?;
    if res.total_masked > 0 {
        record_masked_stats(ctx, res.total_masked);
    }
    Ok(res)
}

pub(crate) fn record_masked_stats(ctx: &Ctx, count: usize) {
    if count == 0 {
        return;
    }
    crate::tools::update_stats(ctx, true, |v| {
        v["privacy"] = serde_json::json!({"masked": v["privacy"]["masked"].as_u64().unwrap_or(0) + count as u64});
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn minimal_test_pdf(lines: &[&str]) -> Vec<u8> {
        // `TL` sets the line height and the page names its font, as in every real PDF. Without them all lines lie on
        // each other, and the pdftotext of the Windows runner mixes their letters.
        let mut stream = String::from("BT /F1 12 Tf 14 TL 72 720 Td ");
        for (i, line) in lines.iter().enumerate() {
            if i > 0 {
                stream.push_str("T* ");
            }
            let escaped = line.replace('\\', "\\\\").replace('(', "\\(").replace(')', "\\)");
            stream.push_str(&format!("({}) Tj ", escaped));
        }
        stream.push_str("ET");
        format!(
            "%PDF-1.4\n1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n\
             2 0 obj << /Type /Pages /Kids [3 0 R] /Count 1 >> endobj\n\
             3 0 obj << /Type /Page /Parent 2 0 R /Resources << /Font << /F1 << /Type /Font /Subtype /Type1 /BaseFont /Helvetica >> >> >> /Contents 4 0 R >> endobj\n\
             4 0 obj << /Length {} >>\nstream\n{}\nendstream\nendobj\ntrailer << /Root 1 0 R >>\n%%EOF\n",
            stream.len(),
            stream
        )
        .into_bytes()
    }

    #[test]
    fn pdf_extraction_and_mandatory_pii_redaction_count_all_items() {
        let dir = std::env::temp_dir().join(format!("penelope-pdf-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let ctx = crate::config::load(&dir.join(".penelope"));
        let fake_key = concat!("sk_live_", "abcdefghijklmnopqrst1234");
        let bytes = minimal_test_pdf(&[
            "Kunde: Herr Max Mustermann, Berlin",
            "E-Mail: max.mustermann@example.de",
            "IBAN: DE89 3704 0044 0532 0130 00",
            &format!("API Key: {fake_key}"),
        ]);
        let res = read_and_redact_bytes(&ctx, &bytes).unwrap();
        assert!(!res.text.contains("max.mustermann@example.de"), "{}", res.text);
        assert!(!res.text.contains("DE89 3704"), "{}", res.text);
        assert!(!res.text.contains(fake_key), "{}", res.text);
        assert!(!res.text.contains("Max Mustermann"), "{}", res.text);
        assert!(res.total_masked >= 4, "expected >= 4 masked items, got {}: {:?}", res.total_masked, res);
        let summary = res.summary_line();
        assert!(summary.contains("items redacted (") && !summary.contains("geschwärzt"), "{summary}");
        crate::i18n::set_test_lang(Some(Lang::De));
        let german = res.summary_line();
        crate::i18n::set_test_lang(None);
        assert!(german.contains("Elemente geschwärzt ("), "{german}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pdf_assist_on_failure_block_fails_closed_without_filter_model() {
        let dir = std::env::temp_dir().join(format!("penelope-pdf-block-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let ctx = crate::config::load(&dir.join(".penelope"));
        std::fs::create_dir_all(&ctx.root).unwrap();
        std::fs::write(
            ctx.root.join("privacy-policy.json"),
            r#"{"defaults":false,"assist":{"mode":"spans","on_failure":"block"}}"#,
        )
        .unwrap();
        let err = redact_pdf_text(&ctx, "Plain contract text without filter model").unwrap_err();
        assert!(err.contains("blocked"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
