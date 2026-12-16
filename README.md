# joomla2static & site2static

Strumenti CLI in Rust per effettuare il crawling di un sito web e ricostruirlo localmente come sito statico puro (HTML, CSS, JS, immagini, font), pronto per qualsiasi hosting statico senza PHP né database:

- **`joomla2static`**: ottimizzato per siti **Joomla** (esclusioni predefinite `/administrator/`, `/component/`, pulizia automatica 4SEO/keepalive/generator/CSRF Joomla).
- **`site2static`**: versione **vanilla / CMS-agnostic** per qualsiasi sito non-Joomla (PHP custom, ASP/ASPX, JSP, HTML statico, altri CMS): nessuna esclusione Joomla, mappatura pulita delle pagine dinamiche `.php`/`.asp`/`.aspx`/`.jsp` in `.html` (o directory `/pagina/` con `--dynamic-pages dir`), pulizia CSRF generica (`_token`, `csrfmiddlewaretoken`, `_wpnonce`, ecc.), report con etichette neutre e tutte le funzionalità avanzate (`--generate-sitemap`, `--replace-forms`, `--inject-*`, `--check`, `--fix-redirects`, `--convert-links`, `--zip`, `--export-astro`).

## Funzionalità principali
- **Crawling concorrente same-site** (`www.example.com == example.com`) con limite di concorrenza (`--concurrency`), `--delay-ms`, `--max-pages`, seeding opzionale da `sitemap.xml` / `sitemapindex` e aggiunta di pagine orfane (es. *thank-you page*) con `--add-url` sia durante il crawl sia a posteriori su cartelle già scaricate.
- **SEF URL Joomla puliti**: `/servizi/consulenza` viene salvato come `servizi/consulenza/index.html`.
- **Riscrittura HTML e CSS completa**: link interni (`--link-mode root-relative|relative`), immagini (`src`, `srcset`, `data-src`, `data-sources`/`data-attrs` YOOtheme/UIkit), stili inline, `<style>`, `@import` e `@font-face` (`cssparser`).
- **Pulizia Joomla & plugin (4SEO)**: rimozione automatica durante il crawl (e offline con `--clean-joomla`) di `<meta name="generator">`, tag `<base>` same-site, token CSRF nascosti nei `<form>`, blocchi runtime **4SEO / Weeblr** (`4SEO_cron`, `4SEO_performance_probe`, pixel `/_wblapi`, preservando invece i meta tag SEO validi come `4SEO_ogp_tag`/`4SEO_auto_canonical`) e script di sessione `keepalive*.js`.
- **Gestione automatica dei redirect HTML**: a fine crawl riscrive in-place tutti gli `<a href>` / `<area href>` puntando direttamente alla destinazione canonica (gestendo sottodirectory, catene `A → B → C` e `#fragment`) e crea stub HTML di redirect ai vecchi URL (`<link rel="canonical">`, `<meta http-equiv="refresh">` e fallback JS). Gli stub possono essere disattivati con `--no-redirect-stubs`.
- **Verifica locale offline (`--check`)**: scansiona tutti i file HTML e CSS nella cartella di output verificando che ogni link interno e asset (`href`, `src`, `srcset`, `data-src`, `data-sources`, CSS `url(...)` / `@import`) esista su disco; segnala eventuali 404 locali, distingue i redirect risolvibili con `--fix-redirects` dai 404 già presenti sul sito sorgente ed esce con exit code `1` se rileva link rotti.
- **Riparazione redirect offline (`--fix-redirects`)**: applica la riscrittura dei link e la generazione degli stub su cartelle già scaricate leggendo i redirect interni da `migration-report.json` (rileva automaticamente `link_mode` dal report ed è combinabile con `--check`).
- **Conversione link offline (`--convert-links`)**: converte in pochi millisecondi tutti i link e gli asset locali (HTML, `srcset`, attributi YOOtheme `data-*`, `<style>`, file `.css` e stub di redirect) di una cartella già scaricata da `relative` a `root-relative` (`/contatti/`, `/images/logo.png`, default) oppure viceversa con `--link-mode relative`, aggiornando anche `link_mode` in `migration-report.json`.
- **Migrazione automatica dei `<form>` via API ECF (`--replace-forms`)**: estrae i campi dei moduli di contatto (escludendo login/ricerche/hidden), deduplica i form identici tra pagine, rileva automaticamente lo stile del sito (colori, `border-radius`, Google Font) per `style.theme` (disattivabile con `--no-auto-style`), li crea e pubblica via API REST ECF (`status: "active"` di default, oppure `--forms-status draft`, con `Idempotency-Key` e cache `forms-map.json`) e sostituisce i `<form>` con lo snippet embed + `embed.js`. Supporta `--dry-run` (con validazione `/api/v1/forms/preview`).
- **Iniezione snippet HTML/JS globali (`--inject-head`, `--inject-body-start`, `--inject-body-end`)**: inietta o aggiorna in modo idempotente codice di template (es. Google Tag Manager, GA4, banner cookie, chat) su tutte le pagine HTML di `--output` (saltando `migration-report.html` e gli stub di redirect). Passando un file vuoto per uno slot rimuove il blocco precedentemente iniettato.
- **Generazione `sitemap.xml` per Google Search Console (`--generate-sitemap`, `--sitemap-base-url`)**: ricrea in `--output/sitemap.xml` una sitemap XML pulita (standard Sitemaps 0.9 con `<loc>` e `<lastmod>` UTC, suddivisione automatica in `<sitemapindex>` + `sitemap-N.xml` oltre 50.000 URL / 50 MB), escludendo automaticamente redirect stub, pagine con `noindex`/`none`, duplicati non-canonical, snapshot query (`_q_*`), report interni ed eventuali `--exclude`. Funziona sia a fine crawl sia offline su cartelle già scaricate (rilevando l'URL pubblico da `migration-report.json` o da `--sitemap-base-url`), ed è inclusa automaticamente nello `--zip`.
- **Pacchetto ZIP pronto per la produzione (`--zip`, `--zip-name`)**: genera nella cartella `--output` un archivio `.zip` (default `<output>/<nome-cartella>.zip`) pronto per essere copiato ed estratto direttamente nella webroot del server in esercizio, escludendo automaticamente `migration-report.json`, `migration-report.html`, `forms-map.json`, file di sistema (`.DS_Store`, `Thumbs.db`, `._*`) e lo ZIP stesso.
- **Esportazione progetto Astro + Sveltia CMS (`--export-astro`, `--astro-blog`)**: trasforma una cartella statica `--output` in un progetto **Astro 5 + Sveltia CMS** pronto all'uso in un solo comando, estraendo automaticamente `Header` (anche dual overlay/solido per homepage + pagine interne), `Footer`, `Layout`, menu dinamico `menu.json` (desktop + mobile), banner `avvisi.json` con auto-scadenza, pannello `/admin/` in italiano con 5 collezioni (**Avvisi e Chiusure**, **Menu di Navigazione**, **Articoli News / Blog**, **Nuove Pagine visuali**, **Pagine del Sito esistenti**), `local_backend: true` e `git init`.
- **Reportistica JSON + HTML**: genera automaticamente `migration-report.json` e `migration-report.html` (con pagine con `<form>`, link rotti + referrer, redirect ed endpoint dinamici).
- **Server statico di preview integrato**: `--serve --output ./dist --port 8080`.

## Uso rapido

```bash
# Build release (compila sia target/release/joomla2static sia target/release/site2static)
cargo build --release

# Crawl completo di un sito generico / non-Joomla con site2static (converte .php/.asp -> .html, genera sitemap e ZIP)
./target/release/site2static \
  --url https://example.com \
  --output ./dist \
  --generate-sitemap \
  --check \
  --zip

# site2static con URL puliti senza estensione (/chi-siamo.php -> /chi-siamo/index.html)
./target/release/site2static \
  --url https://example.com \
  --dynamic-pages dir \
  --output ./dist

# Crawl completo di un sito Joomla (con fix redirect automatico + verifica finale)
./target/release/joomla2static \
  --url https://example.com \
  --sitemap https://example.com/sitemap.xml \
  --output ./dist \
  --concurrency 4 \
  --check

# Crawl con riscrittura dei link ma senza creare file stub per i vecchi URL
./target/release/joomla2static \
  --url https://example.com \
  --output ./dist \
  --no-redirect-stubs

# Anteprima locale del sito generato
./target/release/joomla2static --serve --output ./dist --port 8080

# Verifica offline di link e asset locali (rileva eventuali 404)
./target/release/joomla2static --check --output ./dist

# Ripara redirect interni su una cartella già scaricata e poi verifica
./target/release/joomla2static --fix-redirects --check --output ./dist

# Converte offline tutti i link di una cartella già scaricata da relativi a root-relative (/...) e verifica
./target/release/joomla2static --convert-links --check --output ./dist

# Rimuove offline i residui runtime Joomla / 4SEO (4SEO_cron, 4SEO_performance_probe, keepalive) e rigenera lo ZIP
./target/release/joomla2static --clean-joomla --zip --output ./dist

# Aggiunge una pagina orfana (es. thank-you page) a una cartella già scaricata senza rifare il crawl
./target/release/joomla2static --add-url /grazie.html --output ./dist

# Inietta Google Tag Manager (o altri script globali) su tutte le pagine HTML della cartella
./target/release/joomla2static \
  --inject-head ./gtm-head.html \
  --inject-body-start ./gtm-body.html \
  --output ./dist

# Anteprima estrazione e validazione form tramite API ECF (senza modificare nulla)
ECF_API_KEY="ecf_..." ./target/release/joomla2static \
  --replace-forms --dry-run --output ./dist

# Ricrea e pubblica i form su ECF (con auto-styling dal sito) e sostituisce i <form> nell'HTML statico
ECF_API_KEY="ecf_..." ./target/release/joomla2static \
  --replace-forms --output ./dist --forms-notify info@esempio.it

# Rigenera il report HTML da un report JSON esistente
./target/release/joomla2static --render-report ./dist/migration-report.json

# Ricrea sitemap.xml pulita per Google Search Console da una cartella già scaricata (e rigenera lo ZIP)
./target/release/joomla2static --generate-sitemap --zip --output ./dist

# Ricrea sitemap.xml forzando il dominio pubblico (es. cambio dominio o cartella senza migration-report.json)
./target/release/joomla2static --generate-sitemap --sitemap-base-url https://www.esempio.it --output ./dist

# Crea nella cartella di output lo ZIP pronto per il server in esercizio (default: ./dist/dist.zip)
./target/release/joomla2static --output ./dist --zip

# Oppure con nome personalizzato (dentro --output, aggiunge .zip se manca)
./target/release/joomla2static --output ./dist --zip-name produzione.zip

# Trasforma una cartella statica in un progetto Astro 5 + Sveltia CMS pronto all'uso (con estrazione automatica del blog)
./target/release/joomla2static \
  --output ./dist \
  --export-astro ./sito-astro \
  --astro-blog /novita-arredo-bagno-a-bologna.html
```

## Primo avvio dei binari scaricati (macOS / Windows / Linux)
- **macOS (Gatekeeper):** se macOS blocca il binario scaricato dal browser (*"Apple non è in grado di verificare..."*), sbloccalo una sola volta da terminale con:
  ```bash
  xattr -d com.apple.quarantine ./joomla2static && chmod +x ./joomla2static
  ```
  oppure clicca **Fine** e poi **Impostazioni di Sistema → Privacy e sicurezza → Apri comunque**.
- **Windows (SmartScreen):** clicca **Ulteriori informazioni → Esegui comunque**, oppure da PowerShell esegui `Unblock-File .\joomla2static.exe`.
- **Linux:** `chmod +x ./joomla2static`.

## Guida utente interattiva
Apri [docs/guida-utente.html](docs/guida-utente.html) direttamente nel browser (funziona completamente offline) per consultare la guida completa e usare il **generatore interattivo di riga di comando**.

## Build multi-piattaforma (GitHub Actions)
Ogni push su `main` esegue test, `clippy` e compila entrambi gli eseguibili (`joomla2static` e `site2static`) per **Windows (`x86_64`)**, **macOS (`arm64`)** e **Linux (`x86_64`)**, scaricabili dalla tab **Actions**. Creando un tag `v*` (es. `git tag v0.3.0 && git push --tags`) viene pubblicata automaticamente una GitHub Release con tutti i binari allegati.
