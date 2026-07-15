use crate::config::Settings;
use crate::llm;
use crate::paths;
use crate::segment::{self, EntryBatch};
use crate::validate::{
    self, as_batch_error, backoff_secs, classify_llm_error, quality_checks, BatchError, EntryValidator,
    ErrorKind,
};
use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

const DEFAULT_FRONT_CHARS: usize = 12_000;
const DEFAULT_SAMPLE_BATCHES: usize = 1;
/// Retries after the first attempt (total attempts = retries + 1).
const DEFAULT_RETRIES: u32 = 2;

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
    pub retries: u32,
    pub strict: bool,
}

pub struct ExtractOptions {
    pub job: PathBuf,
    pub entries_per_chunk: usize,
    pub max_batches: Option<usize>,
    pub force: bool,
    pub front_chars: usize,
    pub retries: u32,
    pub strict: bool,
    /// Pula lotes com `batches/NNNNN.ok.json` e faz append em entries.jsonl.
    pub resume: bool,
    /// Só reprocessa lotes em failed_batches / *.failed.json (mesmo TEXT_BATCH).
    pub retry_failed: bool,
}

pub fn default_retries() -> u32 {
    DEFAULT_RETRIES
}

pub fn run_convert(opts: ConvertOptions) -> Result<()> {
    let settings = Settings::load().map_err(|e| anyhow!(e))?;
    let input = opts
        .input
        .canonicalize()
        .with_context(|| format!("input not found: {}", opts.input.display()))?;

    let job_dir = resolve_job_dir(&input, opts.out_dir.as_deref())?;
    let ctx = prepare_job(
        &job_dir,
        Some(&input),
        &settings,
        &JobPrep {
            skip_discover: opts.skip_discover,
            front_chars: opts.front_chars,
            rewrite_source: true,
        },
    )?;

    match opts.mode {
        Mode::Sample => {
            run_sample(
                &settings,
                &ctx,
                opts.entries_per_chunk,
                opts.sample_batches,
                opts.front_chars,
                opts.retries,
                opts.strict,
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
                ExtractRunOpts {
                    entries_per_chunk: opts.entries_per_chunk,
                    max_batches: opts.max_batches,
                    front_chars: opts.front_chars,
                    retries: opts.retries,
                    strict: opts.strict,
                    resume: false,
                    retry_failed: false,
                },
            )?;
        }
    }
    Ok(())
}

pub fn run_extract(opts: ExtractOptions) -> Result<()> {
    let settings = Settings::load().map_err(|e| anyhow!(e))?;
    let job_dir = resolve_existing_job(&opts.job)?;
    ensure_approved_or_force(&job_dir, opts.force)?;

    if opts.resume && opts.retry_failed {
        bail!("use --resume OU --retry-failed (não os dois juntos)");
    }

    let ctx = prepare_job(
        &job_dir,
        None,
        &settings,
        &JobPrep {
            skip_discover: true,
            front_chars: opts.front_chars,
            rewrite_source: false,
        },
    )?;

    if !ctx.schema_path.exists() || !ctx.guide_path.exists() {
        bail!(
            "job sem schemas/guia. Rode:\n  hermes-cli convert <file.txt>\ndepois revise o sample e aprove."
        );
    }

    run_full_extract(
        &settings,
        &ctx,
        ExtractRunOpts {
            entries_per_chunk: opts.entries_per_chunk,
            max_batches: opts.max_batches,
            front_chars: opts.front_chars,
            retries: opts.retries,
            strict: opts.strict,
            resume: opts.resume,
            retry_failed: opts.retry_failed,
        },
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

    // Validate sample against schema before approving (warn only unless empty).
    if let Ok(schema_str) = fs::read_to_string(&schema) {
        if let Ok(validator) = EntryValidator::from_schema_json(&schema_str) {
            match validate::validate_jsonl(&sample, &validator) {
                Ok(rep) if rep.invalid > 0 => {
                    println!(
                        "aviso: sample tem {}/{} entradas inválidas no schema — revise antes de confiar no approve",
                        rep.invalid, rep.total
                    );
                    for e in rep.errors.iter().take(5) {
                        println!("  - {e}");
                    }
                }
                Ok(rep) => {
                    println!("sample schema: {}/{} entradas ok", rep.valid, rep.total);
                }
                Err(e) => println!("aviso: não foi possível validar sample: {e}"),
            }
        }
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

/// Valida `entries.jsonl` ou `sample.jsonl` offline contra o schema do job.
pub fn run_validate(job: &Path, sample: bool) -> Result<()> {
    let job_dir = resolve_existing_job(job)?;
    let schema_path = paths::job_schemas_dir(&job_dir).join("entry.schema.json");
    if !schema_path.exists() {
        bail!("schema ausente: {}", schema_path.display());
    }
    let schema_str = fs::read_to_string(&schema_path)?;
    let validator = EntryValidator::from_schema_json(&schema_str)?;
    if let Some(w) = validator.compile_warning() {
        println!("aviso: {w}");
    }

    let target = if sample {
        job_dir.join("sample.jsonl")
    } else {
        job_dir.join("entries.jsonl")
    };
    if !target.exists() {
        bail!("arquivo ausente: {}", target.display());
    }

    let rep = validate::validate_jsonl(&target, &validator)?;
    println!("validate: {}", target.display());
    println!("  total:   {}", rep.total);
    println!("  valid:   {}", rep.valid);
    println!("  invalid: {}", rep.invalid);
    for e in rep.errors.iter().take(20) {
        println!("  - {e}");
    }
    if rep.errors.len() > 20 {
        println!("  … e mais {} erros", rep.errors.len() - 20);
    }
    if rep.invalid > 0 {
        bail!("{} entrada(s) inválida(s)", rep.invalid);
    }
    println!("ok");
    Ok(())
}

/// Resumo de progresso / falhas do job.
pub fn run_status(job: &Path) -> Result<()> {
    let job_dir = resolve_existing_job(job)?;
    let ok = list_ok_batch_indices(&job_dir)?;
    let failed = load_failed_index(&job_dir)?;
    let failed_set: BTreeSet<usize> = failed.iter().map(|f| f.batch_index).collect();

    println!("job: {}", job_dir.display());
    if job_dir.join("meta.json").exists() {
        if let Ok(meta) = fs::read_to_string(job_dir.join("meta.json")) {
            if let Ok(v) = serde_json::from_str::<Value>(&meta) {
                if let Some(s) = v.get("status").and_then(|x| x.as_str()) {
                    println!("  status:  {s}");
                }
                if let Some(n) = v.get("total_entries_written").and_then(|x| x.as_u64()) {
                    println!("  entries: {n}");
                }
                if let Some(n) = v.get("sample_entries").and_then(|x| x.as_u64()) {
                    println!("  sample:  {n}");
                }
            }
        }
    }
    println!("  lotes ok:     {} {:?}", ok.len(), ok.iter().take(12).collect::<Vec<_>>());
    println!(
        "  lotes failed: {} {:?}",
        failed_set.len(),
        failed_set.iter().take(12).collect::<Vec<_>>()
    );
    for f in failed.iter().take(10) {
        println!(
            "    batch {} [{}] attempts={} — {}",
            f.batch_index, f.kind, f.attempts, f.message
        );
    }
    if failed.len() > 10 {
        println!("    … +{} falhas", failed.len() - 10);
    }
    if job_dir.join("progress.json").exists() {
        println!("  progress: {}", job_dir.join("progress.json").display());
    }
    if !failed_set.is_empty() {
        println!(
            "\n  retomar falhas: hermes-cli extract {} --retry-failed",
            job_dir.file_name().unwrap_or_default().to_string_lossy()
        );
    }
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

struct ExtractRunOpts {
    entries_per_chunk: usize,
    max_batches: Option<usize>,
    front_chars: usize,
    retries: u32,
    strict: bool,
    resume: bool,
    retry_failed: bool,
}

struct BatchMaterials<'a> {
    schema: &'a str,
    guide: &'a str,
    abbreviations: &'a str,
    examples: &'a str,
    validator: &'a EntryValidator,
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

    if !schema_path.exists() || !guide_path.exists() {
        if input.is_some() {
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
    retries: u32,
    strict: bool,
) -> Result<()> {
    // Sample sempre começa limpo (sem resume).
    clear_batch_artifacts(&ctx.job_dir)?;

    let batches = build_batches(ctx, front_chars, entries_per_chunk)?;
    let limit = sample_batches.max(1).min(batches.len());
    println!(
        "fase 2: sample — {} lote(s) de até {} verbetes (retries={retries}, strict={strict})…",
        limit, entries_per_chunk
    );

    let job_schema = fs::read_to_string(&ctx.schema_path)?;
    let guide = fs::read_to_string(&ctx.guide_path).unwrap_or_default();
    let abbreviations = fs::read_to_string(&ctx.abbrev_path).unwrap_or_default();
    let examples = fs::read_to_string(&ctx.examples_path).unwrap_or_default();
    let validator = EntryValidator::from_schema_json(&job_schema)?;
    if let Some(w) = validator.compile_warning() {
        println!("aviso: {w}");
    }

    let materials = BatchMaterials {
        schema: &job_schema,
        guide: &guide,
        abbreviations: &abbreviations,
        examples: &examples,
        validator: &validator,
    };

    let sample_path = ctx.job_dir.join("sample.jsonl");
    let mut out = File::create(&sample_path)?;
    let mut all_entries: Vec<Value> = Vec::new();
    let mut errors = 0usize;
    let mut quality_warns = 0usize;

    for batch in batches.iter().take(limit) {
        print_batch_progress("sample", batch, limit);
        match run_batch_with_retries(settings, &ctx.job_dir, batch, &materials, retries) {
            Ok(outcome) => {
                for e in &outcome.entries {
                    writeln!(out, "{}", serde_json::to_string(e)?)?;
                }
                all_entries.extend(outcome.entries);
                mark_batch_ok(&ctx.job_dir, batch, outcome.attempts)?;
                clear_batch_failed(&ctx.job_dir, batch.batch_index)?;
                if !outcome.quality_warnings.is_empty() {
                    quality_warns += outcome.quality_warnings.len();
                    println!(
                        "{} entradas JSON (warn: {})",
                        outcome.entry_count,
                        outcome.quality_warnings.join("; ")
                    );
                } else {
                    println!("{} entradas JSON", outcome.entry_count);
                }
            }
            Err(e) => {
                errors += 1;
                println!("erro: {e}");
                record_batch_failed(&ctx.job_dir, batch, &e, retries + 1)?;
                if strict || e.kind == ErrorKind::Hard {
                    bail!("sample abortado ({}) no lote {}: {e}", e.kind, batch.batch_index);
                }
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
            "sample_quality_warnings": quality_warns,
            "sample_batches": limit,
            "retries": retries,
            "strict": strict,
            "model": settings.model,
            "api_base": settings.api_base,
            "provider": settings.provider.as_str(),
        }),
    )?;

    println!(
        "sample: {} entradas → {}",
        all_entries.len(),
        sample_path.display()
    );
    if errors > 0 {
        println!("aviso: {errors} lote(s) falharam — ver failed_batches.jsonl / batches/*.failed.json");
    }
    Ok(())
}

fn run_full_extract(settings: &Settings, ctx: &JobCtx, opts: ExtractRunOpts) -> Result<()> {
    let job_schema = fs::read_to_string(&ctx.schema_path)?;
    let guide = fs::read_to_string(&ctx.guide_path).unwrap_or_default();
    let abbreviations = fs::read_to_string(&ctx.abbrev_path).unwrap_or_default();
    let examples = fs::read_to_string(&ctx.examples_path).unwrap_or_default();
    let validator = EntryValidator::from_schema_json(&job_schema)?;
    if let Some(w) = validator.compile_warning() {
        println!("aviso: {w}");
    }

    let materials = BatchMaterials {
        schema: &job_schema,
        guide: &guide,
        abbreviations: &abbreviations,
        examples: &examples,
        validator: &validator,
    };

    let entries_path = ctx.job_dir.join("entries.jsonl");
    let mut total = 0usize;
    let mut errors = 0usize;
    let mut quality_warns = 0usize;
    let mut last_headword: Option<String> = None;
    let mut processed = 0usize;

    if opts.retry_failed {
        let failed = load_failed_index(&ctx.job_dir)?;
        if failed.is_empty() {
            println!("nenhum lote em failed_batches.jsonl — nada a fazer");
            return Ok(());
        }
        println!(
            "fase 2: retry-failed — {} lote(s) (retries={})…",
            failed.len(),
            opts.retries
        );

        let mut out = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&entries_path)?;
        total = count_jsonl_entries(&entries_path)?;

        for rec in &failed {
            let batch = rec.to_entry_batch();
            print_batch_progress("retry", &batch, failed.len());
            match run_batch_with_retries(settings, &ctx.job_dir, &batch, &materials, opts.retries)
            {
                Ok(outcome) => {
                    for e in &outcome.entries {
                        writeln!(out, "{}", serde_json::to_string(e)?)?;
                        total += 1;
                    }
                    last_headword = batch.last_headword.clone();
                    mark_batch_ok(&ctx.job_dir, &batch, outcome.attempts)?;
                    clear_batch_failed(&ctx.job_dir, batch.batch_index)?;
                    processed += 1;
                    println!("{} entradas JSON", outcome.entry_count);
                    write_progress(
                        &ctx.job_dir,
                        &batch,
                        total,
                        last_headword.as_deref(),
                        failed.len(),
                        &list_ok_batch_indices(&ctx.job_dir)?,
                    )?;
                }
                Err(e) => {
                    errors += 1;
                    println!("erro: {e}");
                    record_batch_failed(&ctx.job_dir, &batch, &e, opts.retries + 1)?;
                    if opts.strict || e.kind == ErrorKind::Hard {
                        bail!("extract abortado ({}) no lote {}: {e}", e.kind, batch.batch_index);
                    }
                }
            }
        }

        // Rewrite failed ledger without fixed ones
        rewrite_failed_ledger_from_disk(&ctx.job_dir)?;
    } else {
        if !opts.resume {
            clear_batch_artifacts(&ctx.job_dir)?;
            if entries_path.exists() {
                fs::remove_file(&entries_path)?;
            }
        }

        let batches = build_batches(ctx, opts.front_chars, opts.entries_per_chunk)?;
        let limit = opts.max_batches.unwrap_or(batches.len()).min(batches.len());
        let ok_set = if opts.resume {
            list_ok_batch_indices(&ctx.job_dir)?
        } else {
            BTreeSet::new()
        };

        if opts.resume {
            total = count_jsonl_entries(&entries_path)?;
            println!(
                "fase 2: extract --resume — {}/{} lotes já ok, total entradas={total}…",
                ok_set.len(),
                limit
            );
        } else {
            println!(
                "fase 2: extração completa — {} lote(s) de até {} verbetes (retries={}, strict={})…",
                limit, opts.entries_per_chunk, opts.retries, opts.strict
            );
        }

        let mut out = if opts.resume {
            OpenOptions::new()
                .create(true)
                .append(true)
                .open(&entries_path)?
        } else {
            File::create(&entries_path)?
        };

        for batch in batches.iter().take(limit) {
            if ok_set.contains(&batch.batch_index) {
                continue;
            }
            print_batch_progress("extract", batch, limit);
            match run_batch_with_retries(settings, &ctx.job_dir, batch, &materials, opts.retries)
            {
                Ok(outcome) => {
                    for e in &outcome.entries {
                        writeln!(out, "{}", serde_json::to_string(e)?)?;
                        total += 1;
                    }
                    last_headword = batch.last_headword.clone();
                    mark_batch_ok(&ctx.job_dir, batch, outcome.attempts)?;
                    clear_batch_failed(&ctx.job_dir, batch.batch_index)?;
                    processed += 1;
                    if !outcome.quality_warnings.is_empty() {
                        quality_warns += outcome.quality_warnings.len();
                        println!(
                            "{} entradas JSON (warn: {})",
                            outcome.entry_count,
                            outcome.quality_warnings.join("; ")
                        );
                    } else {
                        println!("{} entradas JSON", outcome.entry_count);
                    }
                    write_progress(
                        &ctx.job_dir,
                        batch,
                        total,
                        last_headword.as_deref(),
                        limit,
                        &list_ok_batch_indices(&ctx.job_dir)?,
                    )?;
                }
                Err(e) => {
                    errors += 1;
                    println!("erro: {e}");
                    record_batch_failed(&ctx.job_dir, batch, &e, opts.retries + 1)?;
                    if opts.strict || e.kind == ErrorKind::Hard {
                        write_meta(
                            &ctx.job_dir,
                            json!({
                                "status": "extract_aborted",
                                "mode": "full",
                                "chunking": "verbetes",
                                "entries_per_chunk": opts.entries_per_chunk,
                                "total_entries_written": total,
                                "batch_errors": errors,
                                "aborted_batch": batch.batch_index,
                                "abort_reason": e.to_string(),
                                "model": settings.model,
                                "api_base": settings.api_base,
                                "provider": settings.provider.as_str(),
                            }),
                        )?;
                        bail!("extract abortado ({}) no lote {}: {e}", e.kind, batch.batch_index);
                    }
                }
            }
        }
    }

    rewrite_failed_ledger_from_disk(&ctx.job_dir)?;
    let remaining_failed = load_failed_index(&ctx.job_dir)?.len();

    write_meta(
        &ctx.job_dir,
        json!({
            "status": if remaining_failed > 0 { "extracted_with_errors" } else { "extracted" },
            "mode": "full",
            "chunking": "verbetes",
            "entries_per_chunk": opts.entries_per_chunk,
            "job_dir": ctx.job_dir.display().to_string(),
            "references": ctx.references_dir.display().to_string(),
            "schemas": ctx.schemas_dir.display().to_string(),
            "entries_file": entries_path.display().to_string(),
            "total_entries_written": total,
            "batch_errors": errors,
            "batches_processed_this_run": processed,
            "quality_warnings": quality_warns,
            "failed_remaining": remaining_failed,
            "last_headword": last_headword,
            "retries": opts.retries,
            "strict": opts.strict,
            "resume": opts.resume,
            "retry_failed": opts.retry_failed,
            "model": settings.model,
            "api_base": settings.api_base,
            "provider": settings.provider.as_str(),
            "export_dictionary": "ainda não — futuro hermes-cli export",
        }),
    )?;

    println!();
    println!("pronto: {total} entradas → {}", entries_path.display());
    if remaining_failed > 0 {
        println!(
            "aviso: {remaining_failed} lote(s) ainda em falha — hermes-cli extract {} --retry-failed",
            ctx.job_dir.file_name().unwrap_or_default().to_string_lossy()
        );
    }
    Ok(())
}

// --- batch execution with retries ---

struct BatchOutcome {
    entries: Vec<Value>,
    entry_count: usize,
    attempts: u32,
    quality_warnings: Vec<String>,
}

fn run_batch_with_retries(
    settings: &Settings,
    job_dir: &Path,
    batch: &EntryBatch,
    materials: &BatchMaterials<'_>,
    retries: u32,
) -> Result<BatchOutcome, BatchError> {
    let max_attempts = retries + 1;
    let mut last_err: Option<BatchError> = None;

    for attempt in 0..max_attempts {
        let feedback = last_err.as_ref().map(|e| e.to_string());
        match extract_and_validate(settings, job_dir, batch, materials, feedback.as_deref()) {
            Ok((entries, warnings)) => {
                return Ok(BatchOutcome {
                    entry_count: entries.len(),
                    entries,
                    attempts: attempt + 1,
                    quality_warnings: warnings,
                });
            }
            Err(e) => {
                if !e.kind.is_retryable() || attempt + 1 >= max_attempts {
                    return Err(e);
                }
                let wait = backoff_secs(attempt);
                eprintln!(
                    "retry {}/{} em {}s ({})…",
                    attempt + 1,
                    retries,
                    wait,
                    e.kind
                );
                thread::sleep(Duration::from_secs(wait));
                last_err = Some(e);
            }
        }
    }

    Err(last_err.unwrap_or_else(|| BatchError {
        kind: ErrorKind::Transient,
        message: "falha desconhecida após retries".into(),
        details: vec![],
    }))
}

fn extract_and_validate(
    settings: &Settings,
    job_dir: &Path,
    batch: &EntryBatch,
    materials: &BatchMaterials<'_>,
    previous_error: Option<&str>,
) -> Result<(Vec<Value>, Vec<String>), BatchError> {
    let raw = match extract_batch_raw(settings, batch, materials, previous_error) {
        Ok(v) => v,
        Err(e) => return Err(as_batch_error(e)),
    };

    let _ = write_batch_raw(job_dir, batch.batch_index, &raw);

    let entries = materials.validator.validate_response(&raw, batch)?;
    let q = quality_checks(batch, &entries);
    // Quality warnings never fail the batch (policy).
    Ok((entries, q.warnings))
}

fn extract_batch_raw(
    settings: &Settings,
    batch: &EntryBatch,
    materials: &BatchMaterials<'_>,
    previous_error: Option<&str>,
) -> Result<Value> {
    let system = r#"You are Hermes, a structured dictionary extractor.
The host app already split the dictionary into COMPLETE headword entries and sent you
one self-contained batch. You do NOT need to remember previous API calls.

Rules:
- Output ONLY JSON: { "entries": [ ... ] }
- Extract every complete dictionary entry present in TEXT_BATCH.
- Do not invent lexicographic content.
- Normalize spaces and line breaks; join end-of-line hyphenation inside an entry.
- Follow the provided JSON schema and extraction guide strictly.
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

    let correction = if let Some(err) = previous_error {
        format!(
            "\n\nPREVIOUS_ATTEMPT_INVALID:\n```\n{}\n```\n\
             Fix the issues above. Return ONLY valid JSON {{ \"entries\": [ ... ] }} \
             that conforms to ENTRY_SCHEMA for every item.\n",
            err
        )
    } else {
        String::new()
    };

    let user = format!(
        "CONTINUITY:\n```json\n{}\n```\n\n\
         ENTRY_SCHEMA:\n```json\n{}\n```\n\n\
         ABBREVIATIONS:\n```json\n{}\n```\n\n\
         EXAMPLES:\n```json\n{}\n```\n\n\
         EXTRACTION_GUIDE:\n```\n{}\n```\n\n\
         TEXT_BATCH (complete entries only; separated by blank lines):\n```\n{}\n```\n\n\
         Extract all entries from TEXT_BATCH into {{ \"entries\": [ ... ] }}.{correction}",
        serde_json::to_string_pretty(&continuity)?,
        truncate(materials.schema, 10_000),
        truncate(materials.abbreviations, 4_000),
        truncate(materials.examples, 4_000),
        truncate(materials.guide, 6_000),
        batch.text,
    );

    llm::chat_json(settings, system, &user).map_err(|e| {
        // re-wrap with classification message for anyhow
        let be = classify_llm_error(&e);
        anyhow!("[{}] {}", be.kind, be.message)
    })
}

// --- ledger / progress / batch artifacts ---

fn batches_dir(job_dir: &Path) -> PathBuf {
    job_dir.join("batches")
}

fn batch_ok_path(job_dir: &Path, idx: usize) -> PathBuf {
    batches_dir(job_dir).join(format!("{idx:05}.ok.json"))
}

fn batch_failed_path(job_dir: &Path, idx: usize) -> PathBuf {
    batches_dir(job_dir).join(format!("{idx:05}.failed.json"))
}

fn batch_raw_path(job_dir: &Path, idx: usize) -> PathBuf {
    batches_dir(job_dir).join(format!("{idx:05}.raw.json"))
}

fn failed_ledger_path(job_dir: &Path) -> PathBuf {
    job_dir.join("failed_batches.jsonl")
}

fn clear_batch_artifacts(job_dir: &Path) -> Result<()> {
    let dir = batches_dir(job_dir);
    if dir.exists() {
        fs::remove_dir_all(&dir)?;
    }
    fs::create_dir_all(&dir)?;
    let ledger = failed_ledger_path(job_dir);
    if ledger.exists() {
        fs::remove_file(&ledger)?;
    }
    let progress = job_dir.join("progress.json");
    if progress.exists() {
        let _ = fs::remove_file(progress);
    }
    Ok(())
}

fn mark_batch_ok(job_dir: &Path, batch: &EntryBatch, attempts: u32) -> Result<()> {
    fs::create_dir_all(batches_dir(job_dir))?;
    let v = json!({
        "status": "ok",
        "batch_index": batch.batch_index,
        "entry_start": batch.entry_start,
        "entry_end": batch.entry_end,
        "entry_count": batch.entry_count,
        "first_headword": batch.first_headword,
        "last_headword": batch.last_headword,
        "attempts": attempts,
        "at": chrono_like_now(),
    });
    fs::write(batch_ok_path(job_dir, batch.batch_index), serde_json::to_string_pretty(&v)?)?;
    // remove failed sibling
    let failed = batch_failed_path(job_dir, batch.batch_index);
    if failed.exists() {
        let _ = fs::remove_file(failed);
    }
    Ok(())
}

fn clear_batch_failed(job_dir: &Path, idx: usize) -> Result<()> {
    let p = batch_failed_path(job_dir, idx);
    if p.exists() {
        fs::remove_file(p)?;
    }
    Ok(())
}

fn record_batch_failed(
    job_dir: &Path,
    batch: &EntryBatch,
    err: &BatchError,
    attempts: u32,
) -> Result<()> {
    fs::create_dir_all(batches_dir(job_dir))?;
    let rec = FailedBatchRecord {
        batch_index: batch.batch_index,
        entry_start: batch.entry_start,
        entry_end: batch.entry_end,
        entry_count: batch.entry_count,
        prev_last_headword: batch.prev_last_headword.clone(),
        first_headword: batch.first_headword.clone(),
        last_headword: batch.last_headword.clone(),
        text_batch: batch.text.clone(),
        kind: err.kind.as_str().to_string(),
        message: err.message.clone(),
        details: err.details.clone(),
        attempts,
        at: chrono_like_now(),
    };
    let v = serde_json::to_value(&rec)?;
    fs::write(
        batch_failed_path(job_dir, batch.batch_index),
        serde_json::to_string_pretty(&v)?,
    )?;
    // append ledger line
    let mut f = OpenOptions::new()
        .create(true)
        .append(true)
        .open(failed_ledger_path(job_dir))?;
    // compact line without full text for grepping (text is in .failed.json)
    let line = json!({
        "batch_index": rec.batch_index,
        "entry_start": rec.entry_start,
        "entry_end": rec.entry_end,
        "kind": rec.kind,
        "message": rec.message,
        "details": rec.details,
        "attempts": rec.attempts,
        "first_headword": rec.first_headword,
        "last_headword": rec.last_headword,
        "failed_file": batch_failed_path(job_dir, batch.batch_index).display().to_string(),
        "at": rec.at,
    });
    writeln!(f, "{}", serde_json::to_string(&line)?)?;
    Ok(())
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct FailedBatchRecord {
    batch_index: usize,
    entry_start: usize,
    entry_end: usize,
    entry_count: usize,
    prev_last_headword: Option<String>,
    first_headword: Option<String>,
    last_headword: Option<String>,
    text_batch: String,
    kind: String,
    message: String,
    details: Vec<String>,
    attempts: u32,
    at: String,
}

impl FailedBatchRecord {
    fn to_entry_batch(&self) -> EntryBatch {
        EntryBatch {
            batch_index: self.batch_index,
            entry_start: self.entry_start,
            entry_end: self.entry_end,
            entry_count: self.entry_count,
            prev_last_headword: self.prev_last_headword.clone(),
            first_headword: self.first_headword.clone(),
            last_headword: self.last_headword.clone(),
            text: self.text_batch.clone(),
        }
    }
}

fn list_ok_batch_indices(job_dir: &Path) -> Result<BTreeSet<usize>> {
    let mut set = BTreeSet::new();
    let dir = batches_dir(job_dir);
    if !dir.exists() {
        return Ok(set);
    }
    for ent in fs::read_dir(dir)? {
        let ent = ent?;
        let name = ent.file_name().to_string_lossy().into_owned();
        if let Some(stem) = name.strip_suffix(".ok.json") {
            if let Ok(idx) = stem.parse::<usize>() {
                set.insert(idx);
            }
        }
    }
    Ok(set)
}

fn load_failed_index(job_dir: &Path) -> Result<Vec<FailedBatchRecord>> {
    let mut out = Vec::new();
    let dir = batches_dir(job_dir);
    if dir.exists() {
        for ent in fs::read_dir(&dir)? {
            let ent = ent?;
            let name = ent.file_name().to_string_lossy().into_owned();
            if name.ends_with(".failed.json") {
                let text = fs::read_to_string(ent.path())?;
                if let Ok(rec) = serde_json::from_str::<FailedBatchRecord>(&text) {
                    out.push(rec);
                }
            }
        }
    }
    out.sort_by_key(|r| r.batch_index);
    out.dedup_by_key(|r| r.batch_index);
    Ok(out)
}

fn rewrite_failed_ledger_from_disk(job_dir: &Path) -> Result<()> {
    let recs = load_failed_index(job_dir)?;
    let path = failed_ledger_path(job_dir);
    if recs.is_empty() {
        if path.exists() {
            fs::remove_file(path)?;
        }
        return Ok(());
    }
    let mut f = File::create(&path)?;
    for rec in recs {
        let line = json!({
            "batch_index": rec.batch_index,
            "entry_start": rec.entry_start,
            "entry_end": rec.entry_end,
            "kind": rec.kind,
            "message": rec.message,
            "details": rec.details,
            "attempts": rec.attempts,
            "first_headword": rec.first_headword,
            "last_headword": rec.last_headword,
            "failed_file": batch_failed_path(job_dir, rec.batch_index).display().to_string(),
            "at": rec.at,
        });
        writeln!(f, "{}", serde_json::to_string(&line)?)?;
    }
    Ok(())
}

fn count_jsonl_entries(path: &Path) -> Result<usize> {
    if !path.exists() {
        return Ok(0);
    }
    let f = File::open(path)?;
    let mut n = 0usize;
    for line in BufReader::new(f).lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        n += 1;
    }
    Ok(n)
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
    completed: &BTreeSet<usize>,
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
        "completed_batch_indices": completed.iter().copied().collect::<Vec<_>>(),
        "completed_count": completed.len(),
        "updated_at": chrono_like_now(),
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
    let under = paths::jobs_dir().join(job);
    if under.is_dir() {
        return Ok(under);
    }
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

fn write_batch_raw(job_dir: &Path, idx: usize, raw: &Value) -> Result<()> {
    fs::create_dir_all(batches_dir(job_dir))?;
    fs::write(batch_raw_path(job_dir, idx), serde_json::to_string_pretty(raw)?)?;
    Ok(())
}
