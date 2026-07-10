# Hermes

Dicionário (texto) → schema + guia **deste** dicionário → **sample para aprovação** → extração completa → (depois) `.dictionary`.

## Chunking por verbete

1. Heurística no CLI encontra inícios de lema no corpo do texto.
2. Agrupa em lotes de **77 verbetes** (configurável).
3. Cada chamada LLM recebe um lote **fechado** + metadados de continuidade
   (`prev_last_headword`, faixa de índices). A LLM **não** mantém estado entre lotes —
   quem “sabe onde continuar” é o CLI (`progress.json`).

## Fluxo padrão

```bash
# 0. API
./Contents/MacOS/hermes-cli config --api-key "…"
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


## Job layout

```
Jobs/<dicionario>/
  schemas/
  references/          # bruto + guide + front-matter
  sample.jsonl
  sample.pretty.json
  approved.json        # após approve
  entries.jsonl        # após extract
  meta.json
```

## Build

```bash
Contents/Sources/build.sh
```
