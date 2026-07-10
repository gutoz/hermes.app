use crate::config::Settings;
use crate::llm;
use crate::paths;
use crate::segment::{self, EntryBatch};
use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

const DEFAULT_FRONT_CHARS: usize = 12_000;
const DEFAULT_SAMPLE_BATCHES: usize = 1;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Descobre estrutura + extrai um sample e para (padrão).
    Sample,
    /// Extração completa (depois do approve, ou --force).
    Full,
}

pub struct ConvertOptions {
    pub input: PathBuf,
    pub out_dir: Option<PathBuf>,
    pub front_chars: usize,
    /// Verbetes por lote enviado à LLM (padrão 77).
    pub entries_per_chunk: usize,
    pub skip_discover: bool,
    /// Quantos lotes no sample (padrão 1 = 77 verbetes).
    pub sample_batches: usize,
    pub mode: Mode,
    pub force: bool,
    /// Limite de lotes na extração full (testes).
    pub max_batches: Option<usize>,
}

pub struct ExtractOptions {
    pub job: PathBuf,
    pub entries_per_chunk: usize,
    pub max_batches: Option<usize>,
    pub force: bool,
    pub front_chars: usize,
}

pub fn run_convert(opts: ConvertOptions) -> Result<()> {
    let settings = Settings::load().map_err(|e| anyhow!(e))?;
    let input = opts
        .input
        .canonicalize()
        .with_context(|| format!("input not found: {}", opts.input.display()))?;

    let job_dir = resolve_job_dir(&input, opts.out_dir.as_deref())?;
    let ctx = prepare_job(&job_dir, Some(&input), &settings, &JobPrep {
        skip_discover: opts.skip_discover,
        front_chars: opts.front_chars,
        rewrite_source: true,
    })?;

    match opts.mode {
        Mode::Sample => {
            run_sample(
                &settings,
                &ctx,
                opts.entries_per_chunk,
                opts.sample_batches,
                opts.front_chars,
            )?;
            println!();
            println!("—— sample pronto para revisão ——");
            println!("  schemas:       {}", ctx.schemas_dir.display());
            println!("  guide:         {}", ctx.guide_path.display());
            println!("  sample:        {}", ctx.job_dir.join("sample.jsonl").display());
            println!("  sample pretty: {}", ctx.job_dir.join("sample.pretty.json").display());
            println!();
            println!("Revise a estrutura. Se estiver ok:");
            println!(
                "  hermes-cli approve {}",
                ctx.job_dir.file_name().unwrap_or_default().to_string_lossy()
            );
            println!(
                "  hermes-cli extract {}",
                ctx.job_dir.file_name().unwrap_or_default().to_string_lossy()
            );
            println!();
            println!("(A conversão completa só roda depois de approve + extract.)");
        }
        Mode::Full => {
            ensure_approved_or_force(&ctx.job_dir, opts.force)?;
            run_full_extract(
                &settings,
                &ctx,
                opts.entries_per_chunk,
                opts.max_batches,
                opts.front_chars,
            )?;
        }
    }
    Ok(())
}

pub fn run_extract(opts: ExtractOptions) -> Result<()> {
    let settings = Settings::load().map_err(|e| anyhow!(e))?;
    let job_dir = resolve_existing_job(&opts.job)?;
    ensure_approved_or_force(&job_dir, opts.force)?;

    let ctx = prepare_job(&job_dir, None, &settings, &JobPrep {
        skip_discover: true,
        front_chars: opts.front_chars,
        rewrite_source: false,
    })?;

    if !ctx.schema_path.exists() || !ctx.guide_path.exists() {
        bail!(
            "job sem schemas/guia. Rode:\n  hermes-cli convert <file.txt>\ndepois revise o sample e aprove."
        );
    }

    run_full_extract(
        &settings,
        &ctx,
        opts.entries_per_chunk,
        opts.max_batches,
        opts.front_chars,
    )?;
    Ok(())
}

pub fn run_approve(job: &Path) -> Result<()> {
    let job_dir = resolve_existing_job(job)?;
    let sample = job_dir.join("sample.jsonl");
    if !sample.exists() {
        bail!(
            "no sample.jsonl in {}. Run convert first to generate a sample.",
            job_dir.display()
        );
    }
    let schema = paths::job_schemas_dir(&job_dir).join("entry.schema.json");
    if !schema.exists() {
        bail!("no schemas/entry.schema.json — run convert first");
    }

    let stamp = json!({
        "approved": true,
        "approved_at": chrono_like_now(),
        "sample": sample.display().to_string(),
        "schema": schema.display().to_string(),
    });
    let path = job_dir.join("approved.json");
    fs::write(&path, serde_json::to_string_pretty(&stamp)?)?;
    update_meta_status(&job_dir, "approved")?;

    println!("approved: {}", path.display());
    println!(
        "next: hermes-cli extract {}",
        job_dir.file_name().unwrap_or_default().to_string_lossy()
    );
    Ok(())
}

// --- job context ---

struct JobPrep {
    skip_discover: bool,
    front_chars: usize,
    rewrite_source: bool,
}

struct JobCtx {
    job_dir: PathBuf,
    schemas_dir: PathBuf,
    references_dir: PathBuf,
    schema_path: PathBuf,
    guide_path: PathBuf,
    abbrev_path: PathBuf,
    examples_path: PathBuf,
    text: String,
}

fn prepare_job(
    job_dir: &Path,
    input: Option<&Path>,
    settings: &Settings,
    prep: &JobPrep,
) -> Result<JobCtx> {
    let schemas_dir = paths::job_schemas_dir(job_dir);
    let references_dir = paths::job_references_dir(job_dir);
    fs::create_dir_all(&schemas_dir)?;
    fs::create_dir_all(&references_dir)?;

    let text = if let Some(input) = input {
        let archived = archive_raw_input(input, &references_dir)?;
        let text = read_text_for_extraction(input, &archived)?;
        if text.trim().is_empty() {
            bail!("no extractable text yet (PDF without text layer needs vision later)");
        }
        let text_snapshot = references_dir.join("source.txt");
        if prep.rewrite_source || !text_snapshot.exists() {
            fs::write(&text_snapshot, &text).context("failed to write references/source.txt")?;
        }
        println!("job:        {}", job_dir.display());
        println!("schemas:    {}", schemas_dir.display());
        println!("references: {}", references_dir.display());
        println!("archived:   {}", archived.display());
        println!("chars:      {}", text.chars().count());
        text
    } else {
        let text_snapshot = references_dir.join("source.txt");
        if !text_snapshot.exists() {
            bail!(
                "missing references/source.txt in {}. Re-run convert with the original file.",
                job_dir.display()
            );
        }
        let text = fs::read_to_string(&text_snapshot)?;
        println!("job:        {}", job_dir.display());
        println!("schemas:    {}", schemas_dir.display());
        println!("references: {}", references_dir.display());
        println!("chars:      {}", text.chars().count());
        text
    };

    let schema_path = schemas_dir.join("entry.schema.json");
    let guide_path = paths::job_extraction_guide_path(job_dir);
    let abbrev_path = schemas_dir.join("abbreviations.json");
    let examples_path = schemas_dir.join("examples.json");

    let need_discover = !(prep.skip_discover && schema_path.exists() && guide_path.exists());
    if need_discover {
        if schema_path.exists() && guide_path.exists() && prep.skip_discover {
            // unreachable
        } else if schema_path.exists() && guide_path.exists() && input.is_none() {
            // extract path with materials present
        } else {
            println!("phase 1: front matter → schemas + extraction guide…");
            let front: String = text.chars().take(prep.front_chars).collect();
            fs::write(references_dir.join("front-matter.txt"), &front)?;

            let materials = discover_from_front_matter(settings, &front)?;
            fs::write(
                &schema_path,
                serde_json::to_string_pretty(&materials.entry_schema)?,
            )?;
            fs::write(&guide_path, &materials.extraction_guide_md)?;
            if let Some(abbr) = materials.abbreviations {
                fs::write(&abbrev_path, serde_json::to_string_pretty(&abbr)?)?;
            }
            if let Some(ex) = materials.examples {
                fs::write(&examples_path, serde_json::to_string_pretty(&ex)?)?;
            }
            println!("  wrote {}", schema_path.display());
            println!("  wrote {}", guide_path.display());
            update_meta_status(job_dir, "discovered")?;
        }
    } else {
        println!("phase 1: reusing existing schemas/ and extraction-guide.md");
    }

    // If still missing (extract with skip and empty job)
    if !schema_path.exists() || !guide_path.exists() {
        if input.is_some() {
            // force discover was skipped incorrectly
            println!("phase 1: front matter → schemas + extraction guide…");
            let front: String = text.chars().take(prep.front_chars).collect();
            fs::write(references_dir.join("front-matter.txt"), &front)?;
            let materials = discover_from_front_matter(settings, &front)?;
            fs::write(
                &schema_path,
                serde_json::to_string_pretty(&materials.entry_schema)?,
            )?;
            fs::write(&guide_path, &materials.extraction_guide_md)?;
            if let Some(abbr) = materials.abbreviations {
                fs::write(&abbrev_path, serde_json::to_string_pretty(&abbr)?)?;
            }
            if let Some(ex) = materials.examples {
                fs::write(&examples_path, serde_json::to_string_pretty(&ex)?)?;
            }
        } else {
            bail!("schemas/guide missing in job {}", job_dir.display());
        }
    }

    Ok(JobCtx {
        job_dir: job_dir.to_path_buf(),
        schemas_dir,
        references_dir,
        schema_path,
        guide_path,
        abbrev_path,
        examples_path,
        text,
    })
}

fn body_text(full: &str, front_chars: usize) -> String {
    let n = full.chars().count();
    let skip = front_chars.min(n);
    let body: String = full.chars().skip(skip).collect();
    if body.chars().count() < 500 {
        full.to_string()
    } else {
        body
    }
}

/// Segmenta o corpo em verbetes, grava índice, devolve lotes de N.
fn build_batches(
    ctx: &JobCtx,
    front_chars: usize,
    entries_per_chunk: usize,
) -> Result<Vec<EntryBatch>> {
    let body = body_text(&ctx.text, front_chars);
    let entries = segment::segment_entries(&body);
    println!(
        "segmentação: {} verbete(s) detectado(s) no corpo (heurística)",
        entries.len()
    );

    if !segment::is_segmentation_reliable(&entries) {
        bail!(
            "poucos verbetes detectados ({}). A heurística de lema pode não combinar com este dump.\n\
             Ajuste o texto ou a heurística em segment.rs. Front matter skip={} chars.",
            entries.len(),
            front_chars
        );
    }

    // Índice para auditoria / debug
    let index_path = ctx.references_dir.join("entries_index.jsonl");
    let mut idx = fs::File::create(&index_path)?;
    for e in &entries {
        writeln!(idx, "{}", segment::index_line(e))?;
    }
    println!("  índice: {}", index_path.display());

    let batches = segment::batch_entries(&entries, entries_per_chunk);
    println!(
        "  lotes: {} × até {} verbetes",
        batches.len(),
        entries_per_chunk
    );
    Ok(batches)
}

fn run_sample(
    settings: &Settings,
    ctx: &JobCtx,
    entries_per_chunk: usize,
    sample_batches: usize,
    front_chars: usize,
) -> Result<()> {
    let batches = build_batches(ctx, front_chars, entries_per_chunk)?;
    let limit = sample_batches.max(1).min(batches.len());
    println!(
        "fase 2: sample — {} lote(s) de até {} verbetes…",
        limit, entries_per_chunk
    );

    let job_schema = fs::read_to_string(&ctx.schema_path)?;
    let guide = fs::read_to_string(&ctx.guide_path).unwrap_or_default();
    let abbreviations = fs::read_to_string(&ctx.abbrev_path).unwrap_or_default();
    let examples = fs::read_to_string(&ctx.examples_path).unwrap_or_default();

    let sample_path = ctx.job_dir.join("sample.jsonl");
    let mut out = fs::File::create(&sample_path)?;
    let mut all_entries: Vec<Value> = Vec::new();
    let mut errors = 0usize;

    for batch in batches.iter().take(limit) {
        print_batch_progress("sample", batch, limit);
        match extract_batch(
            settings,
            batch,
            &job_schema,
            &guide,
            &abbreviations,
            &examples,
        ) {
            Ok(entries) => {
                let n = entries.len();
                for e in &entries {
                    writeln!(out, "{}", serde_json::to_string(e)?)?;
                }
                all_entries.extend(entries);
                println!("{n} entradas JSON");
            }
            Err(e) => {
                errors += 1;
                println!("erro: {e}");
                writeln!(
                    out,
                    "{}",
                    json!({
                        "error": e.to_string(),
                        "batch_index": batch.batch_index,
                        "entry_start": batch.entry_start,
                        "entry_end": batch.entry_end,
                    })
                )?;
            }
        }
    }

    let pretty_path = ctx.job_dir.join("sample.pretty.json");
    fs::write(
        &pretty_path,
        serde_json::to_string_pretty(&json!({ "entries": all_entries }))?,
    )?;

    write_meta(
        &ctx.job_dir,
        json!({
            "status": "awaiting_approval",
            "mode": "sample",
            "chunking": "verbetes",
            "entries_per_chunk": entries_per_chunk,
            "job_dir": ctx.job_dir.display().to_string(),
            "references": ctx.references_dir.display().to_string(),
            "schemas": ctx.schemas_dir.display().to_string(),
            "sample_file": sample_path.display().to_string(),
            "sample_pretty": pretty_path.display().to_string(),
            "sample_entries": all_entries.len(),
            "sample_batch_errors": errors,
            "sample_batches": limit,
            "model": settings.model,
            "api_base": settings.api_base,
        }),
    )?;

    println!(
        "sample: {} entradas → {}",
        all_entries.len(),
        sample_path.display()
    );
    Ok(())
}

fn run_full_extract(
    settings: &Settings,
    ctx: &JobCtx,
    entries_per_chunk: usize,
    max_batches: Option<usize>,
    front_chars: usize,
) -> Result<()> {
    let batches = build_batches(ctx, front_chars, entries_per_chunk)?;
    let limit = max_batches.unwrap_or(batches.len()).min(batches.len());
    println!(
        "fase 2: extração completa — {} lote(s) de até {} verbetes…",
        limit, entries_per_chunk
    );

    let job_schema = fs::read_to_string(&ctx.schema_path)?;
    let guide = fs::read_to_string(&ctx.guide_path).unwrap_or_default();
    let abbreviations = fs::read_to_string(&ctx.abbrev_path).unwrap_or_default();
    let examples = fs::read_to_string(&ctx.examples_path).unwrap_or_default();

    let entries_path = ctx.job_dir.join("entries.jsonl");
    let mut out = fs::File::create(&entries_path)?;
    let mut total = 0usize;
    let mut errors = 0usize;
    let mut last_headword: Option<String> = None;

    for batch in batches.iter().take(limit) {
        print_batch_progress("extract", batch, limit);
        match extract_batch(
            settings,
            batch,
            &job_schema,
            &guide,
            &abbreviations,
            &examples,
        ) {
            Ok(entries) => {
                let n = entries.len();
                for e in entries {
                    writeln!(out, "{}", serde_json::to_string(&e)?)?;
                    total += 1;
                }
                last_headword = batch.last_headword.clone();
                println!("{n} entradas JSON");
                // Progresso para retomar / saber “onde parou” (o CLI controla, não a LLM).
                write_progress(
                    &ctx.job_dir,
                    batch,
                    total,
                    last_headword.as_deref(),
                    limit,
                )?;
            }
            Err(e) => {
                errors += 1;
                println!("erro: {e}");
                let _ = writeln!(
                    out,
                    "{}",
                    json!({
                        "error": e.to_string(),
                        "batch_index": batch.batch_index,
                        "entry_start": batch.entry_start,
                        "entry_end": batch.entry_end,
                        "prev_last_headword": batch.prev_last_headword,
                    })
                );
            }
        }
    }

    write_meta(
        &ctx.job_dir,
        json!({
            "status": "extracted",
            "mode": "full",
            "chunking": "verbetes",
            "entries_per_chunk": entries_per_chunk,
            "job_dir": ctx.job_dir.display().to_string(),
            "references": ctx.references_dir.display().to_string(),
            "schemas": ctx.schemas_dir.display().to_string(),
            "entries_file": entries_path.display().to_string(),
            "total_entries_written": total,
            "batch_errors": errors,
            "batches_processed": limit,
            "last_headword": last_headword,
            "model": settings.model,
            "api_base": settings.api_base,
            "export_dictionary": "ainda não — futuro hermes-cli export",
        }),
    )?;

    println!();
    println!("pronto: {total} entradas → {}", entries_path.display());
    if errors > 0 {
        println!("aviso: {errors} lote(s) falharam");
    }
    Ok(())
}

fn print_batch_progress(label: &str, batch: &EntryBatch, total_batches: usize) {
    print!(
        "  {label} lote {}/{} verbetes {}–{} ({} chars, prev={:?})… ",
        batch.batch_index + 1,
        total_batches,
        batch.entry_start,
        batch.entry_end,
        batch.text.chars().count(),
        batch.prev_last_headword,
    );
    let _ = std::io::stdout().flush();
}

fn write_progress(
    job_dir: &Path,
    batch: &EntryBatch,
    total_written: usize,
    last_headword: Option<&str>,
    total_batches: usize,
) -> Result<()> {
    let v = json!({
        "batch_index": batch.batch_index,
        "batches_total": total_batches,
        "entry_start": batch.entry_start,
        "entry_end": batch.entry_end,
        "next_entry_index": batch.entry_end + 1,
        "total_entries_written": total_written,
        "last_headword": last_headword,
        "first_headword_this_batch": batch.first_headword,
    });
    fs::write(job_dir.join("progress.json"), serde_json::to_string_pretty(&v)?)?;
    Ok(())
}

fn ensure_approved_or_force(job_dir: &Path, force: bool) -> Result<()> {
    let approved = job_dir.join("approved.json");
    if approved.exists() {
        return Ok(());
    }
    if force {
        println!("warning: extracting without approval (--force)");
        return Ok(());
    }
    bail!(
        "sample not approved yet for {}.\n\
         Review sample.jsonl / sample.pretty.json, then:\n\
           hermes-cli approve {}\n\
           hermes-cli extract {}\n\
         Or pass --force to skip approval.",
        job_dir.display(),
        job_dir.file_name().unwrap_or_default().to_string_lossy(),
        job_dir.file_name().unwrap_or_default().to_string_lossy(),
    )
}

fn write_meta(job_dir: &Path, value: Value) -> Result<()> {
    fs::write(job_dir.join("meta.json"), serde_json::to_string_pretty(&value)?)?;
    Ok(())
}

fn update_meta_status(job_dir: &Path, status: &str) -> Result<()> {
    let path = job_dir.join("meta.json");
    let mut v = if path.exists() {
        serde_json::from_str(&fs::read_to_string(&path)?).unwrap_or_else(|_| json!({}))
    } else {
        json!({})
    };
    if let Some(obj) = v.as_object_mut() {
        obj.insert("status".into(), json!(status));
    }
    fs::write(path, serde_json::to_string_pretty(&v)?)?;
    Ok(())
}

/// Lightweight timestamp without chrono dependency.
fn chrono_like_now() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format!("unix:{secs}")
}

// --- discovery / LLM ---

struct DiscoverMaterials {
    entry_schema: Value,
    extraction_guide_md: String,
    abbreviations: Option<Value>,
    examples: Option<Value>,
}

fn discover_from_front_matter(settings: &Settings, front_matter: &str) -> Result<DiscoverMaterials> {
    let system = r#"You are Hermes, a dictionary-structure analyst.
You receive the front matter of ONE dictionary (usage guide, abbreviation lists, cited authors, sample entries if present).
From THAT dictionary alone, produce materials for automated extraction.

Output ONLY valid JSON with this shape:
{
  "entry_schema": { ... JSON Schema draft-2020-12 object for one entry ... },
  "extraction_guide_md": "markdown guide explaining how THIS dictionary marks headwords, etymology, senses, examples, symbols, etc.",
  "abbreviations": { "abbr": "expansion", ... } or null,
  "examples": { "entries": [ ... few realistic parsed examples from the front matter if any ... ] } or null
}

Rules:
- Do not invent lexicographic content that is not supported by the front matter.
- entry_schema must fit THIS work (fields, symbols, homographs, POS labels as used there).
- extraction_guide_md is the instruction set a later LLM will follow to extract entries.
- Prefer clear field names: headword, inflection, etymology, pos, senses, examples, redirects, raw_text, confidence.
- Include "$comment" on the schema naming the dictionary if identifiable.
- abbreviations: map every abbreviation table you can see in the front matter.
- examples: only if sample entries appear in the front matter; otherwise null."#;

    let user = format!(
        "FRONT_MATTER (from the dictionary being converted):\n```\n{}\n```\n\n\
         Produce entry_schema, extraction_guide_md, abbreviations, and examples now.",
        truncate(front_matter, 14_000),
    );

    let val = llm::chat_json(settings, system, &user)?;
    let entry_schema = val
        .get("entry_schema")
        .cloned()
        .ok_or_else(|| anyhow!("LLM response missing entry_schema"))?;
    let extraction_guide_md = val
        .get("extraction_guide_md")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .map(String::from)
        .ok_or_else(|| anyhow!("LLM response missing extraction_guide_md"))?;
    let abbreviations = val.get("abbreviations").cloned().filter(|v| !v.is_null());
    let examples = val.get("examples").cloned().filter(|v| !v.is_null());

    Ok(DiscoverMaterials {
        entry_schema,
        extraction_guide_md,
        abbreviations,
        examples,
    })
}

/// Um lote = verbetes já fechados pelo CLI. A LLM não precisa “lembrar” o lote anterior.
fn extract_batch(
    settings: &Settings,
    batch: &EntryBatch,
    schema: &str,
    guide: &str,
    abbreviations: &str,
    examples: &str,
) -> Result<Vec<Value>> {
    let system = r#"You are Hermes, a structured dictionary extractor.
The host app already split the dictionary into COMPLETE headword entries and sent you
one self-contained batch. You do NOT need to remember previous API calls.

Rules:
- Output ONLY JSON: { "entries": [ ... ] }
- Extract every complete dictionary entry present in TEXT_BATCH.
- Do not invent lexicographic content.
- Normalize spaces and line breaks; join end-of-line hyphenation inside an entry.
- Follow the provided JSON schema and extraction guide.
- Prefer including raw_text when the schema allows it.
- Do not invent entries that are not in TEXT_BATCH.
- CONTINUITY metadata is only for orientation (where this batch sits in the book).
  Previous batch ended before this text; start fresh from the first entry in TEXT_BATCH."#;

    let continuity = json!({
        "batch_index": batch.batch_index,
        "entry_range_1based": format!("{}-{}", batch.entry_start, batch.entry_end),
        "expected_entry_count_approx": batch.entry_count,
        "previous_batch_last_headword": batch.prev_last_headword,
        "this_batch_first_headword": batch.first_headword,
        "this_batch_last_headword": batch.last_headword,
        "note": "Batches are disjoint complete entries. Do not re-extract previous batches."
    });

    let user = format!(
        "CONTINUITY:\n```json\n{}\n```\n\n\
         ENTRY_SCHEMA:\n```json\n{}\n```\n\n\
         ABBREVIATIONS:\n```json\n{}\n```\n\n\
         EXAMPLES:\n```json\n{}\n```\n\n\
         EXTRACTION_GUIDE:\n```\n{}\n```\n\n\
         TEXT_BATCH (complete entries only; separated by blank lines):\n```\n{}\n```\n\n\
         Extract all entries from TEXT_BATCH into {{ \"entries\": [ ... ] }}.",
        serde_json::to_string_pretty(&continuity)?,
        truncate(schema, 10_000),
        truncate(abbreviations, 4_000),
        truncate(examples, 4_000),
        truncate(guide, 6_000),
        batch.text,
    );

    let val = llm::chat_json(settings, system, &user)?;
    let entries = val
        .get("entries")
        .and_then(|e| e.as_array())
        .cloned()
        .ok_or_else(|| anyhow!("resposta da LLM sem array entries"))?;
    Ok(entries)
}

// --- paths / IO ---

fn archive_raw_input(input: &Path, references: &Path) -> Result<PathBuf> {
    let name = input
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_else(|| std::ffi::OsString::from("source.bin"));
    let dest = references.join(&name);
    if !dest.exists() {
        fs::copy(input, &dest)
            .with_context(|| format!("copy {} → {}", input.display(), dest.display()))?;
    }
    Ok(dest)
}

fn resolve_job_dir(input: &Path, out: Option<&Path>) -> Result<PathBuf> {
    if let Some(o) = out {
        fs::create_dir_all(o)?;
        return Ok(o.to_path_buf());
    }
    let stem = input
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("dictionary");
    let slug = sanitize_slug(stem);
    let dir = paths::jobs_dir().join(&slug);
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

pub fn resolve_existing_job(job: &Path) -> Result<PathBuf> {
    if job.is_dir() {
        return Ok(job.canonicalize().unwrap_or_else(|_| job.to_path_buf()));
    }
    // Treat as job slug under Resources/Jobs/
    let under = paths::jobs_dir().join(job);
    if under.is_dir() {
        return Ok(under);
    }
    // slug only (no path)
    if let Some(name) = job.file_name() {
        let under = paths::jobs_dir().join(name);
        if under.is_dir() {
            return Ok(under);
        }
    }
    bail!(
        "job not found: {} (tried as path and under {})",
        job.display(),
        paths::jobs_dir().display()
    )
}

fn sanitize_slug(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if c == '-' || c == '_' || c.is_whitespace() {
            if !out.ends_with('-') {
                out.push('-');
            }
        }
    }
    let out = out.trim_matches('-').to_string();
    if out.is_empty() {
        "job".into()
    } else {
        out
    }
}

fn read_text_for_extraction(original: &Path, archived: &Path) -> Result<String> {
    let path = if archived.exists() { archived } else { original };
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "txt" | "text" | "md" | "jsonl" | "" => {
            fs::read_to_string(path).with_context(|| format!("read {}", path.display()))
        }
        "pdf" => bail!(
            "PDF archived at {} but text extraction is not implemented yet.\n\
             Use a plain-text dump (e.g. Archive.org) for conversion for now.",
            path.display()
        ),
        other => bail!("unsupported extension .{other} (use .txt or .pdf)"),
    }
}

fn truncate(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        s.to_string()
    } else {
        let t: String = s.chars().take(max_chars).collect();
        format!("{t}\n…[truncated]")
    }
}

pub fn default_front_chars() -> usize {
    DEFAULT_FRONT_CHARS
}

pub fn default_entries_per_chunk() -> usize {
    segment::DEFAULT_ENTRIES_PER_CHUNK
}

pub fn default_sample_batches() -> usize {
    DEFAULT_SAMPLE_BATCHES
}
