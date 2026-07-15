# Hermes

Dicionário (texto) → schema + guia **deste** dicionário → **sample para aprovação** → extração completa → (depois) `.dictionary`.

## Build

```bash
Contents/Sources/build.sh
# instala Contents/MacOS/hermes-cli
```

## LLM (provider)

O CLI fala com vários backends. `--provider` grava o provider e preenche `api_base` + `model` padrão (sobrescreva com `--model` / `--api-base` **depois** no mesmo comando).

| Provider | Alias | API |
|----------|-------|-----|
| `grok` | `xai` | xAI (OpenAI-compatible `/chat/completions`) |
| `openai` | `gpt` | OpenAI Chat Completions |
| `anthropic` | `claude` | Anthropic Messages (`x-api-key`) |
| `gemini` | `google` | Google `generateContent` |
| `custom` | | qualquer OpenAI-compatible (`--api-base` + `--model`) |

```bash
./Contents/MacOS/hermes-cli config --list-providers

# Gemini
./Contents/MacOS/hermes-cli config --provider gemini --api-key "$GEMINI_API_KEY"
./Contents/MacOS/hermes-cli config --model gemini-2.5-pro   # opcional

# Claude
./Contents/MacOS/hermes-cli config --provider claude --api-key "$ANTHROPIC_API_KEY"

# Grok (xAI)
./Contents/MacOS/hermes-cli config --provider grok --api-key "$XAI_API_KEY"

# OpenAI
./Contents/MacOS/hermes-cli config --provider openai --api-key "$OPENAI_API_KEY"

# Endpoint próprio / proxy
./Contents/MacOS/hermes-cli config --provider custom \
  --api-base "https://meu-host/v1" --model "meu-modelo" --api-key "…"

./Contents/MacOS/hermes-cli config --show
```

Config fica em `Contents/config.plist` (`provider`, `api_key`, `api_base`, `model`).  
**Não commite chaves.**

## Fluxo padrão

```bash
# 0. API
./Contents/MacOS/hermes-cli config --provider gemini --api-key "…"
./Contents/MacOS/hermes-cli config --show

# 1. Sample (padrão = 1 lote de 77 verbetes)
./Contents/MacOS/hermes-cli convert ~/latim.txt

# 2. Revisar estrutura + validar schema
open Contents/Resources/Jobs/<nome>/sample.pretty.json
./Contents/MacOS/hermes-cli validate <nome> --sample

# 3. Aprovar
./Contents/MacOS/hermes-cli approve <nome>

# 4. Extração completa
./Contents/MacOS/hermes-cli extract <nome>

# 5. Se algum lote falhou
./Contents/MacOS/hermes-cli status <nome>
./Contents/MacOS/hermes-cli extract <nome> --retry-failed

# 6. Conferir JSON final
./Contents/MacOS/hermes-cli validate <nome>
```

### Opções úteis

| Comando | Flags |
|---------|--------|
| `convert` | `--entries-per-chunk N`, `--sample-batches N`, `--front-chars N`, `--retries N`, `--strict`, `--skip-discover`, `--full --force`, `--max-batches N` |
| `extract` | `--entries-per-chunk N`, `--max-batches N`, `--retries N`, `--strict`, `--resume`, `--retry-failed`, `--force` |
| `validate` | `--sample` (valida `sample.jsonl` em vez de `entries.jsonl`) |
| `status` | resumo de lotes ok / failed |
| `config` | `--provider`, `--api-key`, `--model`, `--api-base`, `--list-providers`, `--show` |
| `jobs` | lista jobs em `Resources/Jobs/` |

## Como funciona a coleta e o envio

### 1) Segmentação local (CLI, sem LLM)

1. Lê o `.txt` → `references/source.txt`.
2. Corta **front matter** = primeiros `front_chars` (padrão **12 000** caracteres) → schema/guia.
3. No **corpo**, heurística de lema (`segment.rs`) encontra inícios de verbete.
4. Cada verbete = texto **deste lema até o próximo**.
5. Índice: `references/entries_index.jsonl`.
6. Lotes sequenciais de **77** verbetes (configurável).

### 2) Extração estruturada (LLM por lote)

Cada lote = **uma** chamada + validação local:

1. LLM devolve `{ "entries": [ ... ] }`.
2. **Envelope** + **JSON Schema** do job (`entry.schema.json`) em cada item.
3. Checks de qualidade (contagem ~esperada, first/last headword) → **aviso**, não falha.
4. Sucesso → append em `sample.jsonl` / `entries.jsonl` + `batches/NNNNN.ok.json` + raw em `.raw.json`.

A LLM **não** mantém estado entre lotes.

| Modo | O que envia |
|------|-------------|
| `convert` (sample) | Segmenta tudo; extrai só os primeiros `sample_batches` lotes |
| `extract` | Todos os lotes (ou `--max-batches`) |
| `extract --resume` | Pula lotes com `.ok.json`; append no JSONL |
| `extract --retry-failed` | Só lotes em `*.failed.json` (mesmo `TEXT_BATCH`) |

## Erros de lote

| Tipo | Exemplos | Retry? |
|------|----------|--------|
| `transient` | timeout, 429, 5xx, rede | sim |
| `hard` | 401/403, auth | não (aborta se `--strict` ou sempre no hard final) |
| `parse` | JSON inválido, sem `entries`, array vazio | sim |
| `schema` | item fora de `entry.schema.json` | sim (com feedback do erro) |
| `quality` | contagem fora da banda, headword diverge | **só aviso** |

- **Retries:** padrão `--retries 2` (3 tentativas no total), backoff **2s → 5s → 10s**.
- Em retry de parse/schema, o prompt inclui `PREVIOUS_ATTEMPT_INVALID` com o motivo.
- **`entries.jsonl` / `sample.jsonl` só contêm entradas válidas** — erros **não** misturam no JSONL.
- Falhas finais: `batches/NNNNN.failed.json` (inclui `text_batch`) + `failed_batches.jsonl`.
- `--strict`: aborta no hard error ou após esgotar retries de um lote.

```bash
hermes-cli extract latim --resume
hermes-cli extract latim --retry-failed
hermes-cli validate latim
hermes-cli status latim
```

## Job layout

```
Jobs/<dicionario>/
  schemas/
    entry.schema.json
    abbreviations.json
    examples.json
  references/
    source.txt
    front-matter.txt
    entries_index.jsonl
    extraction-guide.md
  batches/
    00000.ok.json
    00012.failed.json      # TEXT_BATCH + erro + attempts
    00012.raw.json         # última resposta bruta da LLM
  failed_batches.jsonl     # índice compacto das falhas
  sample.jsonl             # só entradas válidas
  sample.pretty.json
  approved.json
  entries.jsonl            # só entradas válidas
  progress.json            # completed_batch_indices, last headword
  meta.json
```

Jobs em runtime **não** são versionados (`Contents/Resources/Jobs/*` no `.gitignore`).

## Arquitetura (módulos Rust)

| Módulo | Papel |
|--------|--------|
| `config.rs` | `config.plist`, providers |
| `llm.rs` | Chat por provider |
| `segment.rs` | Heurística de lema + lotes |
| `validate.rs` | Envelope, JSON Schema, quality, classificação de erro |
| `convert.rs` | Job, sample, extract, retry/resume, ledger |
| `paths.rs` | Paths do bundle |
| `main.rs` | CLI |

## Limitações conhecidas

- Front matter por contagem fixa de caracteres (pode cortar o início do léxico).
- Texto OCR ruidoso gera falsos lemas; a segmentação é heurística.
- `entries.jsonl` após `--retry-failed` pode ficar fora de ordem de `batch_index` (append); o export futuro pode reordenar.
- Export para `.dictionary` ainda não implementado.
