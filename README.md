# joomla2static

Strumento CLI in Rust per effettuare il crawling di un sito web Joomla e ricostruirlo localmente come sito statico puro (HTML, CSS, JS, immagini, font), pronto per qualsiasi hosting statico senza PHP né database.

## Funzionalità principali
- **Crawling concorrente same-site** (`www.example.com == example.com`) con limite di concorrenza (`--concurrency`), `--delay-ms`, `--max-pages` e seeding opzionale da `sitemap.xml` / `sitemapindex`.
- **SEF URL Joomla puliti**: `/servizi/consulenza` viene salvato come `servizi/consulenza/index.html`.
- **Riscrittura HTML e CSS completa**: link interni (`--link-mode root-relative|relative`), immagini (`src`, `srcset`, `data-src`, `data-sources`/`data-attrs` YOOtheme/UIkit), stili inline, `<style>`, `@import` e `@font-face` (`cssparser`).
- **Pulizia Joomla**: rimozione `<meta name="generator">`, tag `<base>` same-site e token CSRF nascosti nei `<form>`.
- **Reportistica JSON + HTML**: genera automaticamente `migration-report.json` e `migration-report.html` (con pagine con `<form>`, link rotti + referrer, redirect ed endpoint dinamici).
- **Server statico di preview integrato**: `--serve --output ./dist --port 8080`.

## Uso rapido

```bash
# Build release
cargo build --release

# Crawl completo di un sito Joomla
./target/release/joomla2static \
  --url https://example.com \
  --sitemap https://example.com/sitemap.xml \
  --output ./dist \
  --concurrency 4

# Anteprima locale del sito generato
./target/release/joomla2static --serve --output ./dist --port 8080

# Rigenera il report HTML da un report JSON esistente
./target/release/joomla2static --render-report ./dist/migration-report.json
```

## Build multi-piattaforma (GitHub Actions)
Ogni push su `main` esegue test, `clippy` e compila gli eseguibili per **Windows (`x86_64`)**, **macOS (`arm64`)** e **Linux (`x86_64`)**, scaricabili dalla tab **Actions**. Creando un tag `v*` (es. `git tag v0.1.0 && git push --tags`) viene pubblicata automaticamente una GitHub Release con i binari allegati.
