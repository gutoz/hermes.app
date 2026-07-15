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
**Não commite chaves** — use variáveis de ambiente na hora do `config`.

## Fluxo padrão

```bash
# 0. API
./Contents/MacOS/hermes-cli config --provider gemini --api-key "…"
./Contents/MacOS/hermes-cli config --show

# 1. Sample (padrão = 1 lote de 77 verbetes)
./Contents/MacOS/hermes-cli convert ~/latim.txt

# 2. Revisar estrutura
open Contents/Resources/Jobs/<nome>/sample.pretty.json

# 3. Aprovar
./Contents/MacOS/hermes-cli approve <nome>

# 4. Extração completa
./Contents/MacOS/hermes-cli extract <nome>
```

### Opções úteis

| Comando | Flags |
|---------|--------|
| `convert` | `--entries-per-chunk N`, `--sample-batches N`, `--front-chars N`, `--skip-discover`, `--full --force`, `--max-batches N` |
| `extract` | `--entries-per-chunk N`, `--max-batches N`, `--force` |
| `config` | `--provider`, `--api-key`, `--model`, `--api-base`, `--list-providers`, `--show` |
| `jobs` | lista jobs em `Resources/Jobs/` |

## Como funciona a coleta e o envio

Há **duas** etapas distintas:

### 1) Segmentação local (CLI, sem LLM)

1. Lê o `.txt` → `references/source.txt`.
2. Corta **front matter** = primeiros `front_chars` (padrão **12 000** caracteres) → schema/guia.
3. No **corpo** restante, heurística de lema (`segment.rs`) encontra inícios de verbete (boundary + lema + `,`/POS).
4. Cada verbete = texto **deste lema até o próximo**.
5. Grava índice de auditoria: `references/entries_index.jsonl`.
6. Agrupa em lotes sequenciais de **77** verbetes (configurável).

Não há amostragem aleatória: o lote 0 são os primeiros 77 spans na ordem do corpo, o lote 1 os próximos 77, etc.

> **Nota:** se o front matter fixo em chars “engolir” o início real do dicionário (ex.: letra `a`), o sample começa no meio do A. Ajustar `--front-chars` ou melhorar a detecção de início do corpo.

### 2) Extração estruturada (LLM por lote)

Cada lote vira **uma** chamada com:

- schema + guia + abreviaturas do job  
- `TEXT_BATCH` (verbetes já fechados, separados por linha em branco)  
- metadados de continuidade (`prev_last_headword`, faixa de índices) — **orientação**, não memória  

A LLM **não** mantém estado entre lotes. Quem controla a ordem é o CLI.

| Modo | O que envia |
|------|-------------|
| `convert` (sample) | Segmenta **tudo**, mas só extrai os primeiros `sample_batches` lotes (padrão 1) |
| `extract` / `--full` | Todos os lotes (ou até `--max-batches`) |

O `.txt` **não** é normalizado antes (espaços, `¬` de fim de linha, quebras no meio da palavra). O prompt pede à LLM para normalizar espaços/hifenização **dentro** do verbete; a detecção de lema usa o texto cru.

## Erros de lote (comportamento atual)

Se a LLM falhar num chunk (HTTP, JSON inválido, resposta sem `entries`, etc.):

| Comportamento | Hoje |
|---------------|------|
| Retry automático | **Não** |
| Continua nos lotes seguintes | **Sim** |
| Registro | Linha de erro no JSONL + contador em `meta.json` + log no terminal |
| Buraco no dicionário | As entradas daquele lote **não** são gravadas |
| Retomar só o lote falho | **Não** implementado |
| `progress.json` | Atualizado só em **sucesso**; hoje só é escrito, **não** usado para resume |

Exemplo de linha de erro em `entries.jsonl` / `sample.jsonl`:

```json
{
  "error": "LLM HTTP 500: …",
  "batch_index": 12,
  "entry_start": 925,
  "entry_end": 1001,
  "prev_last_headword": "azymus"
}
```

`sample.pretty.json` e a contagem de entradas **só** incluem sucessos.  
Melhorias (retry, `failed_batches`, resume) → branch `feature/error`.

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
    entries_index.jsonl   # todos os spans detectados
    extraction-guide.md
    <arquivo-original>
  sample.jsonl
  sample.pretty.json
  approved.json           # após approve
  entries.jsonl           # após extract (verbetes + linhas de erro)
  progress.json           # último lote OK (extract)
  meta.json
```

Jobs em runtime **não** são versionados (`Contents/Resources/Jobs/*` no `.gitignore`).

## Arquitetura (módulos Rust)

| Módulo | Papel |
|--------|--------|
| `config.rs` | `config.plist`, providers, defaults de base/model |
| `llm.rs` | Chat por provider (OpenAI-compatible, Anthropic, Gemini) |
| `segment.rs` | Heurística de lema + lotes de N verbetes |
| `convert.rs` | Job, discover, sample, extract, approve |
| `paths.rs` | Paths do bundle `.app` |
| `main.rs` | CLI |

## Limitações conhecidas

- Front matter por contagem fixa de caracteres (pode cortar o início do léxico).
- Texto OCR ruidoso gera falsos lemas / spans colados; a segmentação é heurística.
- Lotes falhos não são reenviados automaticamente (ver `feature/error`).
- Export para `.dictionary` ainda não implementado.
