//! Validação de respostas LLM: envelope, JSON Schema do job, checks de qualidade.

use crate::segment::EntryBatch;
use anyhow::{anyhow, Context, Result};
use serde_json::Value;
use std::fmt;

/// Classificação do erro de um lote (decide retry vs abort).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    /// Rede, 429, 5xx, timeout — retry com backoff.
    Transient,
    /// 401/403, config inválida — não adianta retry.
    Hard,
    /// JSON quebrado / sem `entries` / array vazio.
    Parse,
    /// Item não casa com `entry.schema.json`.
    Schema,
}

impl ErrorKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Transient => "transient",
            Self::Hard => "hard",
            Self::Parse => "parse",
            Self::Schema => "schema",
        }
    }

    pub fn is_retryable(self) -> bool {
        matches!(self, Self::Transient | Self::Parse | Self::Schema)
    }
}

impl fmt::Display for ErrorKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone)]
pub struct BatchError {
    pub kind: ErrorKind,
    pub message: String,
    /// Detalhes (paths de schema, etc.) para retry prompt / ledger.
    pub details: Vec<String>,
}

impl fmt::Display for BatchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "[{}] {}", self.kind, self.message)?;
        if !self.details.is_empty() {
            write!(f, " ({})", self.details.iter().take(3).cloned().collect::<Vec<_>>().join("; "))?;
        }
        Ok(())
    }
}

impl std::error::Error for BatchError {}

/// Validador compilado a partir de `entry.schema.json`.
pub struct EntryValidator {
    /// Se a compilação do schema falhar, validamos só checks semânticos leves.
    compiled: Option<jsonschema::Validator>,
    compile_warning: Option<String>,
}

impl EntryValidator {
    pub fn from_schema_json(schema_str: &str) -> Result<Self> {
        let raw_schema: Value =
            serde_json::from_str(schema_str).context("entry.schema.json não é JSON válido")?;
        Self::from_schema_value(raw_schema)
    }

    pub fn from_schema_value(raw_schema: Value) -> Result<Self> {
        let (compiled, compile_warning) = match jsonschema::validator_for(&raw_schema) {
            Ok(v) => (Some(v), None),
            Err(e) => (
                None,
                Some(format!(
                    "JSON Schema do job não compilou ({e}); usando só checks semânticos"
                )),
            ),
        };
        let _ = raw_schema; // used only for compile
        Ok(Self {
            compiled,
            compile_warning,
        })
    }

    pub fn compile_warning(&self) -> Option<&str> {
        self.compile_warning.as_deref()
    }

    /// Valida um único verbete.
    pub fn validate_entry(&self, entry: &Value, index: usize) -> Result<(), Vec<String>> {
        let mut errors = Vec::new();

        if let Some(v) = &self.compiled {
            for err in v.iter_errors(entry) {
                errors.push(format!(
                    "entries[{index}]{}: {}",
                    err.instance_path, err
                ));
            }
        }

        // Checks semânticos mínimos (sempre).
        match entry.get("headword").and_then(|h| h.as_str()) {
            Some(h) if !h.trim().is_empty() => {}
            Some(_) => errors.push(format!("entries[{index}].headword: string vazia")),
            None => {
                // required no schema do job, mas se schema não compilou ainda exigimos
                if self.compiled.is_none() {
                    errors.push(format!("entries[{index}].headword: ausente"));
                }
            }
        }

        if let Some(raw) = entry.get("raw_text").and_then(|r| r.as_str()) {
            if raw.trim().is_empty() {
                errors.push(format!("entries[{index}].raw_text: string vazia"));
            } else if let Some(hw) = entry.get("headword").and_then(|h| h.as_str()) {
                let hw_n = normalize_token(hw);
                let raw_n = normalize_token(raw);
                // headword “parece” no raw (prefixo alfabético, tolerante a OCR)
                if hw_n.len() >= 2 && !raw_n.contains(&hw_n) {
                    // warn-level only when schema already failed? keep as soft detail
                    // Don't fail hard — OCR/macron mismatches are common.
                    let _ = hw_n;
                }
            }
        }

        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }

    /// Valida envelope `{ "entries": [...] }` e cada item.
    /// Retorna entradas válidas ou BatchError.
    pub fn validate_response(
        &self,
        response: &Value,
        batch: &EntryBatch,
    ) -> Result<Vec<Value>, BatchError> {
        let entries = match response.get("entries") {
            Some(Value::Array(a)) => a,
            Some(_) => {
                return Err(BatchError {
                    kind: ErrorKind::Parse,
                    message: "`entries` não é um array".into(),
                    details: vec![],
                });
            }
            None => {
                return Err(BatchError {
                    kind: ErrorKind::Parse,
                    message: "resposta da LLM sem campo `entries`".into(),
                    details: vec![],
                });
            }
        };

        if entries.is_empty() && batch.entry_count > 0 {
            return Err(BatchError {
                kind: ErrorKind::Parse,
                message: format!(
                    "array entries vazio (esperados ~{} verbetes no lote)",
                    batch.entry_count
                ),
                details: vec![],
            });
        }

        let mut all_schema_errors = Vec::new();
        let mut valid = Vec::with_capacity(entries.len());
        for (i, e) in entries.iter().enumerate() {
            match self.validate_entry(e, i) {
                Ok(()) => valid.push(e.clone()),
                Err(errs) => all_schema_errors.extend(errs),
            }
        }

        if !all_schema_errors.is_empty() {
            // Lote inteiro falha se qualquer item for inválido (política limpa).
            return Err(BatchError {
                kind: ErrorKind::Schema,
                message: format!(
                    "{}/{} entradas falharam no JSON Schema",
                    all_schema_errors.len().min(entries.len()),
                    entries.len()
                ),
                details: all_schema_errors.into_iter().take(12).collect(),
            });
        }

        Ok(valid)
    }
}

/// Avisos de qualidade (não falham o lote sozinhos).
pub struct QualityReport {
    pub warnings: Vec<String>,
}

/// Contagem fora da banda e headwords de continuidade.
pub fn quality_checks(batch: &EntryBatch, entries: &[Value]) -> QualityReport {
    let mut warnings = Vec::new();
    let n = entries.len();
    let expected = batch.entry_count;

    if expected > 0 {
        let lo = ((expected as f64) * 0.5).floor() as usize;
        let hi = ((expected as f64) * 1.3).ceil() as usize;
        let lo = lo.max(1);
        if n < lo || n > hi.max(expected + 5) {
            warnings.push(format!(
                "contagem {n} fora da banda esperada ~{expected} (aceito {lo}–{})",
                hi.max(expected + 5)
            ));
        }
    }

    if let (Some(exp), Some(got)) = (
        batch.first_headword.as_deref(),
        entries
            .first()
            .and_then(|e| e.get("headword"))
            .and_then(|h| h.as_str()),
    ) {
        if !headwords_loose_match(exp, got) {
            warnings.push(format!(
                "primeiro headword diverge: esperado≈{exp:?}, obtido={got:?}"
            ));
        }
    }

    if let (Some(exp), Some(got)) = (
        batch.last_headword.as_deref(),
        entries
            .last()
            .and_then(|e| e.get("headword"))
            .and_then(|h| h.as_str()),
    ) {
        if !headwords_loose_match(exp, got) {
            warnings.push(format!(
                "último headword diverge: esperado≈{exp:?}, obtido={got:?}"
            ));
        }
    }

    QualityReport { warnings }
}

/// Classifica erro de transporte/LLM a partir da mensagem.
pub fn classify_llm_error(err: &anyhow::Error) -> BatchError {
    let message = format!("{err:#}");
    let lower = message.to_ascii_lowercase();

    let kind = if lower.contains("401")
        || lower.contains("403")
        || lower.contains("api_key")
        || lower.contains("invalid api")
        || lower.contains("unauthorized")
        || lower.contains("permission")
        || lower.contains("authentication")
    {
        ErrorKind::Hard
    } else if lower.contains("429")
        || lower.contains("500")
        || lower.contains("502")
        || lower.contains("503")
        || lower.contains("504")
        || lower.contains("timeout")
        || lower.contains("timed out")
        || lower.contains("connection")
        || lower.contains("reset")
        || lower.contains("temporarily")
        || lower.contains("rate limit")
        || lower.contains("overloaded")
    {
        ErrorKind::Transient
    } else if lower.contains("json")
        || lower.contains("parse")
        || lower.contains("empty content")
        || lower.contains("did not return valid")
    {
        ErrorKind::Parse
    } else {
        // default: retry a couple times
        ErrorKind::Transient
    };

    BatchError {
        kind,
        message,
        details: vec![],
    }
}

fn normalize_token(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(|c| c.to_lowercase())
        .collect()
}

fn headwords_loose_match(a: &str, b: &str) -> bool {
    let na = normalize_token(a);
    let nb = normalize_token(b);
    if na.is_empty() || nb.is_empty() {
        return true;
    }
    na == nb || na.starts_with(&nb) || nb.starts_with(&na) || na.contains(&nb) || nb.contains(&na)
}

/// Valida offline um JSONL de entradas.
pub fn validate_jsonl(path: &std::path::Path, validator: &EntryValidator) -> Result<ValidateReport> {
    use std::io::{BufRead, BufReader};
    let file = std::fs::File::open(path)
        .with_context(|| format!("open {}", path.display()))?;
    let reader = BufReader::new(file);
    let mut report = ValidateReport::default();
    for (line_no, line) in reader.lines().enumerate() {
        let line = line?;
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        report.total += 1;
        let v: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(e) => {
                report.invalid += 1;
                report.errors.push(format!("line {}: JSON inválido: {e}", line_no + 1));
                continue;
            }
        };
        if v.get("error").is_some() {
            report.invalid += 1;
            report.errors.push(format!(
                "line {}: registro de erro legado no JSONL (não é entry)",
                line_no + 1
            ));
            continue;
        }
        match validator.validate_entry(&v, line_no) {
            Ok(()) => report.valid += 1,
            Err(errs) => {
                report.invalid += 1;
                report.errors.extend(errs.into_iter().take(5));
            }
        }
    }
    Ok(report)
}

#[derive(Debug, Default)]
pub struct ValidateReport {
    pub total: usize,
    pub valid: usize,
    pub invalid: usize,
    pub errors: Vec<String>,
}

pub fn backoff_secs(attempt: u32) -> u64 {
    // attempt 0 = first failure → 2s, then 5s, then 10s
    match attempt {
        0 => 2,
        1 => 5,
        _ => 10,
    }
}

/// Garante que um valor é BatchError ou classifica.
pub fn as_batch_error(err: anyhow::Error) -> BatchError {
    if let Some(be) = err.downcast_ref::<BatchError>() {
        return be.clone();
    }
    // try chain
    let s = format!("{err:#}");
    if s.contains("[schema]") || s.contains("JSON Schema") {
        return BatchError {
            kind: ErrorKind::Schema,
            message: s,
            details: vec![],
        };
    }
    classify_llm_error(&anyhow!("{s}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn dummy_batch(n: usize) -> EntryBatch {
        EntryBatch {
            batch_index: 0,
            entry_start: 1,
            entry_end: n,
            entry_count: n,
            prev_last_headword: None,
            first_headword: Some("amor".into()),
            last_headword: Some("aqua".into()),
            text: "amor, ōris m.\n\naqua, ae f.".into(),
        }
    }

    #[test]
    fn rejects_missing_entries_key() {
        let schema = json!({
            "type": "object",
            "required": ["headword", "raw_text"],
            "properties": {
                "headword": {"type": "string"},
                "raw_text": {"type": "string"}
            }
        });
        let v = EntryValidator::from_schema_value(schema).unwrap();
        let err = v
            .validate_response(&json!({"foo": 1}), &dummy_batch(2))
            .unwrap_err();
        assert_eq!(err.kind, ErrorKind::Parse);
    }

    #[test]
    fn accepts_valid_entries() {
        let schema = json!({
            "type": "object",
            "required": ["headword", "raw_text"],
            "properties": {
                "headword": {"type": "string"},
                "raw_text": {"type": "string"}
            },
            "additionalProperties": true
        });
        let v = EntryValidator::from_schema_value(schema).unwrap();
        let resp = json!({
            "entries": [
                {"headword": "amor", "raw_text": "amor, ōris m. amor"},
                {"headword": "aqua", "raw_text": "aqua, ae f. água"}
            ]
        });
        let entries = v.validate_response(&resp, &dummy_batch(2)).unwrap();
        assert_eq!(entries.len(), 2);
    }

    #[test]
    fn rejects_schema_invalid_entry() {
        let schema = json!({
            "type": "object",
            "required": ["headword", "raw_text"],
            "properties": {
                "headword": {"type": "string"},
                "raw_text": {"type": "string"}
            },
            "additionalProperties": false
        });
        let v = EntryValidator::from_schema_value(schema).unwrap();
        let resp = json!({
            "entries": [
                {"headword": "amor", "raw_text": "amor", "bogus": true}
            ]
        });
        let err = v
            .validate_response(&resp, &dummy_batch(1))
            .unwrap_err();
        assert_eq!(err.kind, ErrorKind::Schema);
    }

    #[test]
    fn classifies_401_as_hard() {
        let e = classify_llm_error(&anyhow!("LLM HTTP 401: unauthorized"));
        assert_eq!(e.kind, ErrorKind::Hard);
    }

    #[test]
    fn classifies_429_as_transient() {
        let e = classify_llm_error(&anyhow!("LLM HTTP 429: rate limit"));
        assert_eq!(e.kind, ErrorKind::Transient);
    }
}
