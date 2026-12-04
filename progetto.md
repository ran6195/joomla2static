Agisci come un Senior Systems & Rust Engineer. Dobbiamo progettare e sviluppare uno strumento CLI in Rust (chiamiamolo `joomla2static`) che effettui il crawling di un sito web esistente (nello specifico siti basati su CMS Joomla) e lo ricostruisca interamente in locale come sito statico puro (HTML, CSS, JS, asset multimediali), pronto per essere servito senza PHP o database.

### REGOLE OPERATIVE FONDAMENTALI
1. **NON scrivere codice di implementazione finché non abbiamo approvato il piano.**
2. Procedi rigorosamente **per step incrementali**. Al termine di ogni step, fermati, mostra cosa è stato fatto, spiega come testarlo e attendi la mia conferma prima di passare allo step successivo.
3. Mantieni il codice modulare, idiomatico, ben documentato e gestisci gli errori in modo robusto (es. usando `anyhow` / `thiserror`, senza `unwrap()` ingiustificati).

---

### REQUISITI FUNZIONALI E TECNICI DEL TOOL
- **Input CLI (via `clap`):**
  - URL di partenza (es. `https://example.com`) e opzionalmente URL della `sitemap.xml`.
  - Directory di output locale (es. `./dist`).
  - Limite di concorrenza (numero massimo di richieste simultanee, per non sovraccaricare il server PHP di origine).
  - Opzioni per escludere pattern URL (es. `/component/`, `?tmpl=component`, parametri di paginazione o query string inutili).
- **Crawling e Scoperta:**
  - Deve restare strettamente sullo stesso dominio/host (no link esterni).
  - Deve gestire i SEF URL di Joomla (es. `/servizi/consulenza` -> salvato come `/servizi/consulenza/index.html` per mantenere gli URL puliti senza regole di rewrite complesse).
  - Normalizzazione degli URL per evitare duplicati (trailing slash, ancoraggi `#`, query string irrilevanti).
- **Estrazione e Riscrittura Asset:**
  - Scaricare tutti gli asset locali: immagini (`src`, `srcset`, `data-src`), fogli di stile CSS, script JS, font, favicon.
  - Parsare i file CSS scaricati per individuare e scaricare anche le risorse interne (`url(...)` per font `@font-face` e immagini di background).
  - Riscrivere tutti i link interni e i percorsi degli asset nell'HTML e nei CSS affinché funzionino in locale e su qualsiasi hosting statico (percorsi relativi o root-relative coerenti).
- **Pulizia specifica per Joomla:**
  - Rimozione del tag `<meta name="generator" content="Joomla!...">`.
  - Rimozione o disattivazione sicura di token CSRF nascosti nei `<form>` e segnalazione (log/report finali) di eventuali `<form>` o endpoint dinamici rilevati che richiederanno un'azione manuale post-migrazione.
- **Output e Reportistica:**
  - Barra di avanzamento o log puliti durante l'esecuzione.
  - Generazione di un report finale (es. `migration-report.json` o riepilogo a terminale) con: pagine scaricate, asset scaricati, link rotti (404/500) rilevati sul sito sorgente, e lista delle pagine contenenti `<form>` o script sospetti.

---

### FASE 0: PIANIFICAZIONE (IL TUO COMPITO ORA)
Prima di creare file o scrivere codice:
1. Proponi l'**architettura dei moduli** del progetto Rust (es. `cli`, `crawler`, `parser`, `rewriter`, `downloader`, `reporter`).
2. Indica lo **stack di crate** consigliato nel `Cargo.toml` motivando brevemente ogni scelta (es. `tokio`, `reqwest`, `scraper`, `url`, `clap`, gestione CSS, ecc.).
3. Suddividi lo sviluppo in **5-6 Step incrementali e verificabili** (dal setup base + fetch singola pagina fino al crawling completo, riscrittura CSS/HTML e reportistica).

Presentami questo piano dettagliato e attendi la mia approvazione per avviare lo **Step 1**.