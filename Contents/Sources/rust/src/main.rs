mod config;
mod convert;
mod llm;
mod paths;
mod segment;
mod validate;

use convert::{ConvertOptions, ExtractOptions, Mode};
use std::path::PathBuf;

fn main() {
    let args: Vec<String> = std::env::args().collect();

    if args.len() == 2 && looks_like_input(&args[1]) {
        run_convert(&args[1], &[]);
        return;
    }

    match args.get(1).map(String::as_str) {
        Some("config") => cmd_config(&args[2..]),
        Some("convert") => {
            let rest = &args[2..];
            let input = rest
                .iter()
                .find(|a| !a.starts_with('-') || looks_like_input(a))
                .cloned();
            match input {
                Some(path) => run_convert(&path, rest),
                None => {
                    eprintln!("Erro: convert precisa de um arquivo (.txt)");
                    print_usage();
                    std::process::exit(1);
                }
            }
        }
        Some("approve") => {
            let job = args.get(2).cloned().unwrap_or_else(|| {
                eprintln!("Erro: approve precisa do slug ou path do job");
                print_usage();
                std::process::exit(1);
            });
            if let Err(e) = convert::run_approve(&PathBuf::from(job)) {
                eprintln!("Erro: {e:#}");
                std::process::exit(1);
            }
        }
        Some("extract") => {
            let rest = &args[2..];
            let job = rest
                .iter()
                .find(|a| !a.starts_with('-'))
                .cloned()
                .unwrap_or_else(|| {
                    eprintln!("Erro: extract precisa do slug ou path do job");
                    print_usage();
                    std::process::exit(1);
                });
            run_extract(&job, rest);
        }
        Some("validate") => {
            let rest = &args[2..];
            let job = rest
                .iter()
                .find(|a| !a.starts_with('-'))
                .cloned()
                .unwrap_or_else(|| {
                    eprintln!("Erro: validate precisa do slug ou path do job");
                    print_usage();
                    std::process::exit(1);
                });
            let sample = rest.iter().any(|a| a == "--sample");
            if let Err(e) = convert::run_validate(&PathBuf::from(job), sample) {
                eprintln!("Erro: {e:#}");
                std::process::exit(1);
            }
        }
        Some("status") => {
            let job = args.get(2).cloned().unwrap_or_else(|| {
                eprintln!("Erro: status precisa do slug ou path do job");
                print_usage();
                std::process::exit(1);
            });
            if let Err(e) = convert::run_status(&PathBuf::from(job)) {
                eprintln!("Erro: {e:#}");
                std::process::exit(1);
            }
        }
        Some("schemas") | Some("jobs") => cmd_schemas(),
        Some("help") | Some("-h") | Some("--help") | None => print_usage(),
        Some(other) if looks_like_input(other) => run_convert(other, &args[2..]),
        Some(other) => {
            eprintln!("Comando desconhecido: {other}");
            print_usage();
            std::process::exit(1);
        }
    }
}

fn looks_like_input(s: &str) -> bool {
    if s.starts_with('-') {
        return false;
    }
    let lower = s.to_ascii_lowercase();
    lower.ends_with(".txt")
        || lower.ends_with(".text")
        || lower.ends_with(".md")
        || lower.ends_with(".pdf")
        || (std::path::Path::new(s).exists() && !std::path::Path::new(s).is_dir())
}

fn cmd_config(args: &[String]) {
    if args.is_empty() {
        config::Settings::show();
        return;
    }
    if args
        .iter()
        .any(|a| a == "--list-providers" || a == "list-providers")
    {
        config::Settings::list_providers();
        return;
    }
    if args.iter().any(|a| a == "--show" || a == "show") && args.len() == 1 {
        config::Settings::show();
        return;
    }

    let mut i = 0;
    let mut did = false;
    while i < args.len() {
        match args[i].as_str() {
            "--provider" | "-p" => {
                let name = args.get(i + 1).cloned().unwrap_or_else(|| {
                    eprintln!(
                        "Erro: --provider precisa de um nome (grok|openai|anthropic|gemini|custom)"
                    );
                    eprintln!("  hermes-cli config --list-providers");
                    std::process::exit(1);
                });
                if let Err(e) = config::Settings::save_provider(&name) {
                    eprintln!("Erro: {e}");
                    std::process::exit(1);
                }
                i += 2;
                did = true;
            }
            "--api-key" | "--apikey" => {
                let key = args.get(i + 1).cloned().unwrap_or_else(|| {
                    eprintln!("Erro: --api-key precisa de um valor");
                    std::process::exit(1);
                });
                if let Err(e) = config::Settings::save_api_key(&key) {
                    eprintln!("Erro: {e}");
                    std::process::exit(1);
                }
                i += 2;
                did = true;
            }
            "--api-base" | "--base" => {
                let base = args.get(i + 1).cloned().unwrap_or_else(|| {
                    eprintln!("Erro: --api-base precisa de um valor");
                    std::process::exit(1);
                });
                if let Err(e) = config::Settings::save_api_base(&base) {
                    eprintln!("Erro: {e}");
                    std::process::exit(1);
                }
                i += 2;
                did = true;
            }
            "--model" => {
                let model = args.get(i + 1).cloned().unwrap_or_else(|| {
                    eprintln!("Erro: --model precisa de um valor");
                    std::process::exit(1);
                });
                if let Err(e) = config::Settings::save_model(&model) {
                    eprintln!("Erro: {e}");
                    std::process::exit(1);
                }
                i += 2;
                did = true;
            }
            "--show" => {
                config::Settings::show();
                i += 1;
                did = true;
            }
            "--list-providers" => {
                config::Settings::list_providers();
                i += 1;
                did = true;
            }
            other => {
                eprintln!("Opção de config desconhecida: {other}");
                print_usage();
                std::process::exit(1);
            }
        }
    }
    if !did {
        print_usage();
        std::process::exit(1);
    }
}

fn run_convert(input: &str, args: &[String]) {
    let mut out_dir: Option<PathBuf> = None;
    let mut front_chars = convert::default_front_chars();
    let mut entries_per_chunk = convert::default_entries_per_chunk();
    let mut sample_batches = convert::default_sample_batches();
    let mut skip_discover = false;
    let mut max_batches: Option<usize> = None;
    let mut mode = Mode::Sample;
    let mut force = false;
    let mut retries = convert::default_retries();
    let mut strict = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--out" | "-o" => {
                out_dir = args.get(i + 1).map(PathBuf::from);
                i += 2;
            }
            "--front-chars" => {
                front_chars = parse_usize(args.get(i + 1), "--front-chars");
                i += 2;
            }
            "--entries-per-chunk" | "--verbetes-por-lote" => {
                entries_per_chunk = parse_usize(args.get(i + 1), "--entries-per-chunk");
                i += 2;
            }
            "--chunk-chars" => {
                eprintln!("aviso: --chunk-chars foi substituído por --entries-per-chunk (verbetes)");
                i += 2;
            }
            "--sample-batches" | "--sample-chunks" => {
                sample_batches = parse_usize(args.get(i + 1), "--sample-batches");
                i += 2;
            }
            "--max-batches" | "--max-chunks" => {
                max_batches = Some(parse_usize(args.get(i + 1), "--max-batches"));
                i += 2;
            }
            "--retries" => {
                retries = parse_u32(args.get(i + 1), "--retries");
                i += 2;
            }
            "--strict" => {
                strict = true;
                i += 1;
            }
            "--skip-discover" | "--skip-schema" => {
                skip_discover = true;
                i += 1;
            }
            "--full" => {
                mode = Mode::Full;
                i += 1;
            }
            "--force" => {
                force = true;
                i += 1;
            }
            s if s == input || looks_like_input(s) => {
                i += 1;
            }
            other if other.starts_with('-') => {
                eprintln!("Opção convert desconhecida: {other}");
                print_usage();
                std::process::exit(1);
            }
            _ => i += 1,
        }
    }

    let opts = ConvertOptions {
        input: PathBuf::from(input),
        out_dir,
        front_chars,
        entries_per_chunk,
        skip_discover,
        sample_batches,
        mode,
        force,
        max_batches,
        retries,
        strict,
    };

    if let Err(e) = convert::run_convert(opts) {
        eprintln!("Erro: {e:#}");
        std::process::exit(1);
    }
}

fn run_extract(job: &str, args: &[String]) {
    let mut entries_per_chunk = convert::default_entries_per_chunk();
    let mut max_batches: Option<usize> = None;
    let mut force = false;
    let mut front_chars = convert::default_front_chars();
    let mut retries = convert::default_retries();
    let mut strict = false;
    let mut resume = false;
    let mut retry_failed = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--entries-per-chunk" | "--verbetes-por-lote" => {
                entries_per_chunk = parse_usize(args.get(i + 1), "--entries-per-chunk");
                i += 2;
            }
            "--chunk-chars" => {
                eprintln!("aviso: --chunk-chars foi substituído por --entries-per-chunk");
                i += 2;
            }
            "--max-batches" | "--max-chunks" => {
                max_batches = Some(parse_usize(args.get(i + 1), "--max-batches"));
                i += 2;
            }
            "--front-chars" => {
                front_chars = parse_usize(args.get(i + 1), "--front-chars");
                i += 2;
            }
            "--retries" => {
                retries = parse_u32(args.get(i + 1), "--retries");
                i += 2;
            }
            "--strict" => {
                strict = true;
                i += 1;
            }
            "--resume" => {
                resume = true;
                i += 1;
            }
            "--retry-failed" => {
                retry_failed = true;
                i += 1;
            }
            "--force" => {
                force = true;
                i += 1;
            }
            s if s == job => i += 1,
            other if other.starts_with('-') => {
                eprintln!("Opção extract desconhecida: {other}");
                print_usage();
                std::process::exit(1);
            }
            _ => i += 1,
        }
    }

    let opts = ExtractOptions {
        job: PathBuf::from(job),
        entries_per_chunk,
        max_batches,
        force,
        front_chars,
        retries,
        strict,
        resume,
        retry_failed,
    };

    if let Err(e) = convert::run_extract(opts) {
        eprintln!("Erro: {e:#}");
        std::process::exit(1);
    }
}

fn parse_usize(v: Option<&String>, flag: &str) -> usize {
    let s = v.unwrap_or_else(|| {
        eprintln!("Erro: {flag} precisa de um número");
        std::process::exit(1);
    });
    s.parse().unwrap_or_else(|_| {
        eprintln!("Erro: {flag} deve ser um inteiro positivo");
        std::process::exit(1);
    })
}

fn parse_u32(v: Option<&String>, flag: &str) -> u32 {
    let s = v.unwrap_or_else(|| {
        eprintln!("Erro: {flag} precisa de um número");
        std::process::exit(1);
    });
    s.parse().unwrap_or_else(|_| {
        eprintln!("Erro: {flag} deve ser um inteiro ≥ 0");
        std::process::exit(1);
    })
}

fn cmd_schemas() {
    let jobs = paths::jobs_dir();
    println!("jobs: {}", jobs.display());
    match std::fs::read_dir(&jobs) {
        Ok(rd) => {
            let mut names: Vec<_> = rd
                .filter_map(|e| e.ok())
                .filter(|e| e.path().is_dir())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            if names.is_empty() {
                println!("  (nenhum ainda — rode convert num dicionário)");
                return;
            }
            for n in names {
                let job = jobs.join(&n);
                let status = read_status(&job);
                println!("  {n}/  [{status}]");
                list_dir_files(&paths::job_schemas_dir(&job), "    schemas/");
                list_dir_files(&paths::job_references_dir(&job), "    references/");
            }
        }
        Err(e) => {
            eprintln!("Erro ao ler jobs: {e}");
            std::process::exit(1);
        }
    }
}

fn read_status(job: &std::path::Path) -> String {
    if job.join("failed_batches.jsonl").exists() {
        if job.join("entries.jsonl").exists() {
            return "extracted_with_errors".into();
        }
    }
    if job.join("approved.json").exists() {
        if job.join("entries.jsonl").exists() {
            return "extracted".into();
        }
        return "approved".into();
    }
    if job.join("sample.jsonl").exists() {
        return "awaiting_approval".into();
    }
    if paths::job_schemas_dir(job)
        .join("entry.schema.json")
        .exists()
    {
        return "discovered".into();
    }
    "new".into()
}

fn list_dir_files(dir: &std::path::Path, label: &str) {
    print!("{label}");
    match std::fs::read_dir(dir) {
        Ok(rd) => {
            let mut names: Vec<_> = rd
                .filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            if names.is_empty() {
                println!("(vazio)");
            } else {
                println!("{}", names.join(", "));
            }
        }
        Err(_) => println!("(ausente)"),
    }
}

fn print_usage() {
    eprintln!(
        "\
Hermes — dicionário → JSON (CLI)

Fluxo (padrão = sample → approve → extract):
  1) hermes-cli convert <arquivo.txt>     # schemas + 1 lote de 77 verbetes
  2) revise Jobs/<nome>/sample.pretty.json
  3) hermes-cli approve <nome>
  4) hermes-cli extract <nome>            # todos os lotes de 77

Chunking: o CLI segmenta verbetes por heurística de lema e manda lotes
fechados. A LLM NÃO precisa lembrar o lote anterior — o CLI controla
continuidade (progress.json + prev_last_headword no prompt).

Config (LLM):
  hermes-cli config --list-providers
  hermes-cli config --provider <grok|openai|anthropic|gemini|custom>
  hermes-cli config --api-key <KEY> [--model NAME] [--api-base URL]
  hermes-cli config --show
  hermes-cli jobs

Convert:
  --entries-per-chunk N   verbetes por lote (padrão: 77)
  --sample-batches N      lotes no sample (padrão: 1)
  --front-chars N         chars de front matter (padrão: 12000)
  --retries N             retries por lote após 1ª falha (padrão: 2)
  --strict                aborta no hard error ou falha final do lote
  --skip-discover
  --full --force          extrair tudo sem sample (não recomendado)
  --max-batches N

Extract:
  --entries-per-chunk N
  --max-batches N
  --retries N
  --strict
  --resume                pula lotes com batches/NNNNN.ok.json (append)
  --retry-failed          só reprocessa failed_batches (mesmo TEXT_BATCH)
  --force

Validação / status:
  hermes-cli validate <nome>           # entries.jsonl × schema
  hermes-cli validate <nome> --sample  # sample.jsonl × schema
  hermes-cli status <nome>             # lotes ok / failed

Erros de lote:
  - retry automático (transient/parse/schema) com backoff 2s/5s/10s
  - entries.jsonl só com entradas válidas (erros em failed_batches.jsonl)
  - batches/NNNNN.ok.json | .failed.json | .raw.json
"
    );
}
