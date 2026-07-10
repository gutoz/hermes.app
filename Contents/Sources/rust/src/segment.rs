//! Segmentação de dicionário em verbetes (heurística) e lotes de N entradas.
//!
//! A continuidade entre chamadas LLM **não** depende da memória do modelo:
//! o CLI recorta verbetes “fechados” e manda lotes autossuficientes, com
//! metadados (índice, lema anterior, lema do início do lote).

use serde_json::{json, Value};

/// Default: 77 verbetes por chamada de extração.
pub const DEFAULT_ENTRIES_PER_CHUNK: usize = 77;

/// Abaixo disso, a heurística provavelmente falhou no texto.
const MIN_RELIABLE_ENTRIES: usize = 15;

#[derive(Debug, Clone)]
pub struct EntrySpan {
    /// Índice 0-based na lista de verbetes do corpo do dicionário.
    pub index: usize,
    pub headword_guess: String,
    pub text: String,
    pub char_start: usize,
    pub char_end: usize,
}

#[derive(Debug, Clone)]
pub struct EntryBatch {
    /// Índice 0-based do lote.
    pub batch_index: usize,
    /// Primeiro verbete do lote (1-based, para humanos / prompt).
    pub entry_start: usize,
    /// Último verbete do lote (1-based, inclusivo).
    pub entry_end: usize,
    pub entry_count: usize,
    /// Último lema do lote anterior (orientação).
    pub prev_last_headword: Option<String>,
    /// Primeiro lema deste lote.
    pub first_headword: Option<String>,
    /// Último lema deste lote.
    pub last_headword: Option<String>,
    /// Texto: verbetes completos separados por linha em branco.
    pub text: String,
}

/// Segmenta o **corpo** do dicionário (já sem front matter, se possível) em verbetes.
pub fn segment_entries(body: &str) -> Vec<EntrySpan> {
    let starts = find_entry_starts(body);
    if starts.is_empty() {
        return Vec::new();
    }

    let chars: Vec<char> = body.chars().collect();
    let mut entries = Vec::with_capacity(starts.len());

    for (i, &(char_start, ref headword)) in starts.iter().enumerate() {
        let char_end = starts
            .get(i + 1)
            .map(|(s, _)| *s)
            .unwrap_or(chars.len());
        if char_end <= char_start {
            continue;
        }
        let text: String = chars[char_start..char_end].iter().collect();
        let text = text.trim().to_string();
        if text.is_empty() {
            continue;
        }
        entries.push(EntrySpan {
            index: entries.len(),
            headword_guess: headword.clone(),
            text,
            char_start,
            char_end,
        });
    }
    entries
}

/// Agrupa verbetes em lotes de `per_chunk` (ex.: 77).
pub fn batch_entries(entries: &[EntrySpan], per_chunk: usize) -> Vec<EntryBatch> {
    let per = per_chunk.max(1);
    let mut batches = Vec::new();
    let mut i = 0usize;
    let mut batch_index = 0usize;

    while i < entries.len() {
        let end = (i + per).min(entries.len());
        let slice = &entries[i..end];
        let prev_last = if i == 0 {
            None
        } else {
            Some(entries[i - 1].headword_guess.clone())
        };
        let text = slice
            .iter()
            .map(|e| e.text.as_str())
            .collect::<Vec<_>>()
            .join("\n\n");
        batches.push(EntryBatch {
            batch_index,
            entry_start: i + 1,
            entry_end: end,
            entry_count: slice.len(),
            prev_last_headword: prev_last,
            first_headword: slice.first().map(|e| e.headword_guess.clone()),
            last_headword: slice.last().map(|e| e.headword_guess.clone()),
            text,
        });
        batch_index += 1;
        i = end;
    }
    batches
}

pub fn is_segmentation_reliable(entries: &[EntrySpan]) -> bool {
    entries.len() >= MIN_RELIABLE_ENTRIES
}

/// Índice compacto para auditoria (references/entries_index.jsonl).
pub fn index_line(entry: &EntrySpan) -> Value {
    json!({
        "index": entry.index,
        "headword_guess": entry.headword_guess,
        "char_start": entry.char_start,
        "char_end": entry.char_end,
        "chars": entry.text.chars().count(),
    })
}

// --- heurística de início de verbete ---

/// Encontra (char_offset, headword_guess) de cada lema candidato.
fn find_entry_starts(body: &str) -> Vec<(usize, String)> {
    let chars: Vec<char> = body.chars().collect();
    let n = chars.len();
    let mut starts: Vec<(usize, String)> = Vec::new();
    let mut i = 0usize;

    while i < n {
        // Candidato: início de texto, após newline, ou após fim de frase + espaço.
        if !is_boundary_before(&chars, i) {
            i += 1;
            continue;
        }

        // Pular espaços no início da linha.
        let mut j = i;
        while j < n && (chars[j] == ' ' || chars[j] == '\t') {
            j += 1;
        }
        if j >= n {
            break;
        }

        if let Some((headword, lemma_len)) = match_lemma_at(&chars, j) {
            // Confirmar “cara de verbete”: depois do lema costuma vir vírgula / espaço + flexão ou POS.
            let after = j + lemma_len;
            if looks_like_entry_after_lemma(&chars, after) {
                // Evitar duplicar offsets muito próximos (ruído).
                if starts
                    .last()
                    .map(|(s, _)| j.saturating_sub(*s) > 3)
                    .unwrap_or(true)
                {
                    starts.push((j, headword));
                }
                i = after;
                continue;
            }
        }
        i += 1;
    }

    starts
}

fn is_boundary_before(chars: &[char], i: usize) -> bool {
    if i == 0 {
        return true;
    }
    let prev = chars[i - 1];
    if prev == '\n' || prev == '\r' {
        return true;
    }
    // Após pontuação de fecho + espaço (verbete no mesmo parágrafo — comum em OCR).
    if prev.is_whitespace() {
        // olhar um pouco para trás
        let mut k = i - 1;
        while k > 0 && chars[k].is_whitespace() {
            k -= 1;
        }
        matches!(chars[k], '.' | ';' | '!' | '?' | '»' | ')' | ']')
    } else {
        false
    }
}

fn match_lemma_at(chars: &[char], j: usize) -> Option<(String, usize)> {
    if j >= chars.len() || !is_lemma_char(chars[j]) {
        return None;
    }
    // Lema não começa com dígito; preferir letra minúscula/maiúscula latina.
    if !chars[j].is_alphabetic() {
        return None;
    }

    let mut k = j;
    while k < chars.len() && is_lemma_char(chars[k]) {
        k += 1;
    }
    // Superscript / homógrafo: ¹ ² ³ ou dígito colado
    while k < chars.len() && is_homograph_mark(chars[k]) {
        k += 1;
    }

    let len = k - j;
    if len < 2 || len > 48 {
        return None;
    }
    let headword: String = chars[j..k].iter().collect();
    // Filtrar lixo óbvio
    let lower = headword.to_lowercase();
    if is_stop_headword(&lower) {
        return None;
    }
    Some((headword, len))
}

fn looks_like_entry_after_lemma(chars: &[char], after: usize) -> bool {
    let mut i = after;
    while i < chars.len() && (chars[i] == ' ' || chars[i] == '\t') {
        i += 1;
    }
    if i >= chars.len() {
        return false;
    }
    // clássico: "amō, āre" / "compārō¹, ās, āre"
    if chars[i] == ',' {
        return true;
    }
    // às vezes: "et praep." / "ab  prep."
    if chars[i].is_alphabetic() {
        // POS curto ou paradigma
        let rest: String = chars[i..].iter().take(12).collect();
        let r = rest.to_lowercase();
        if r.starts_with("adj")
            || r.starts_with("subst")
            || r.starts_with("prep")
            || r.starts_with("adv")
            || r.starts_with("conj")
            || r.starts_with("interj")
            || r.starts_with("v.")
            || r.starts_with("m.")
            || r.starts_with("f.")
            || r.starts_with("n.")
            || r.starts_with("part")
            || r.starts_with("pron")
        {
            return true;
        }
    }
    false
}

fn is_lemma_char(c: char) -> bool {
    c.is_alphabetic()
        || matches!(
            c,
            'ā' | 'ē'
                | 'ī'
                | 'ō'
                | 'ū'
                | 'ȳ'
                | 'ă'
                | 'ĕ'
                | 'ĭ'
                | 'ŏ'
                | 'ŭ'
                | 'Ā'
                | 'Ē'
                | 'Ī'
                | 'Ō'
                | 'Ū'
                | 'æ'
                | 'œ'
                | 'Æ'
                | 'Œ'
                | '-'
                | '\''
                | '’'
        )
}

fn is_homograph_mark(c: char) -> bool {
    matches!(c, '¹' | '²' | '³' | '⁴' | '1' | '2' | '3' | '4')
}

fn is_stop_headword(lower: &str) -> bool {
    matches!(
        lower,
        "the"
            | "and"
            | "see"
            | "cf"
            | "ibid"
            | "page"
            | "vol"
            | "cap"
            | "ibidem"
            | "nota"
            | "obs"
            | "etc"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn segments_simple_latinish_block() {
        let body = "\
amō, ās, āre v. tr. amar
amor, ōris m. amor, afeição
bonus, a, um adj. bom
";
        let entries = segment_entries(body);
        assert!(entries.len() >= 2, "got {:?}", entries.iter().map(|e| &e.headword_guess).collect::<Vec<_>>());
        let batches = batch_entries(&entries, 2);
        assert!(!batches.is_empty());
        assert_eq!(batches[0].entry_count, 2.min(entries.len()));
    }
}
