# Laertes & Penelope — Master-Roadmap 1.0 & 2.0, Schwachstellenanalyse & LTP v1

Dieses Dokument fasst den geprüften 24-Sprint-Fahrplan für **Penelope 1.0 (100 kuratierte Punkte)**, **Penelope 2.0 (50 kuratierte Punkte)**, die ökosystemweite Schwachstellenanalyse sowie die binäre Spezifikation des **Laertes Triangle Protocol (LTP v1)** zusammen.

---

## 1. Übersicht der 24 Sprints

- **Phase A (Sprints 1–4):** Master-Roadmap, `requestAnimationFrame`-Streaming-Batching (`Penelope-Desktop`), `requestAnimationFrame`-Factory-Canvas-Throttling, `website`-Sync & Laertes-Blue-Redesign-Integration inkl. Core Web Vitals.
- **Phase B (Sprints 5–11):** Panic-sichere RAII-Guards in `clusters.rs`, LTP v1 Binärprotokoll (`protocol.rs`), Content-Addressed Store & Merkle-Journal (`store.rs`), zustandslose Dreiecks-Rollen & fail-closed Utis-Privacy-Brücke (`roles.rs`), High-Speed `mpsc`-Pipeline + Aktivierung von `budget.rs`/`cascade.rs`/`sisyphus.rs`/`speculate.rs` (`pipeline.rs`, `metrics.rs`), CLI-Befehle `penelope triangle status|bench|simulate`, Desktop-Integration & Live-Token-Savings HUD.
- **Phase C (Sprints 12–15):** Abtrennbare, verschiebbare & animierte Blobs (In-App Floating + Orb-Modus + native Tauri `blob-*` Pop-Out-Fenster mit Least-Privilege Capability), persistenter `.penelope/agents-ui-state.json`, QA-Audit-Erweiterung.
- **Phase D (Sprints 16–24):** `website` Device-Login-Portierung & scoped `pen_desk_`-Auth, `/api/v1/releases/latest` + CI-Wiederherstellung, `messages-api` & `server-infrastructure` Verdrahtung, End-to-End Desktop↔Website-Verbindung, gehärteter CLI-Auto-Updater & 5-Target Cross-Platform Releases, Desktop-Icons (`icon.icns`) & Tauri Cross-Platform Releases, Lizenz-Harmonisierung über alle 7 Repos, Voll-Verifikation + Diff-Critic, Release-Builds + atomare Installation + PR-Merges.

---

## 2. Laertes Triangle Protocol (LTP v1)

```text
+--------+---------+-------+------+---------------+-------------------------+
| MAGIC  | VERSION | FLAGS | KIND | PAYLOAD_LEN   | SHA-256 (UNCOMPRESSED)  |
| "LTP1" |   u8=1  |  u8   |  u8  | u32 big-end   |        32 Bytes         |
+--------+---------+-------+------+---------------+-------------------------+
|                       PAYLOAD (JSON/Bytes, optional DEFLATE)              |
+---------------------------------------------------------------------------+
```

- **Max-Frame-Size:** `4 MiB` (vor Allokation geprüft)
- **Max-Decompressed-Size:** `16 MiB` (Zip-Bomb-Schutz via `Read::take`)
- **Kontext-Budgets:** `Utis` (1.024 Tokens), `Nostos` (1.024 Tokens), `Telemach` (4.096 Tokens), `Orchestrator` (200.000 Tokens)
- **Zero-Loss-Garantie:** Content-Addressed Artifacts (`.penelope/triangle/blobs/`) + Merkle-verknüpftes `journal.ltp` + test-verifizierte lokale Retry-Eskalation (`max_local_retries = 2`, `max_hops = 6`).

---

## 3. Kuratierte Checklisten (100 Punkte v1.0 & 50 Punkte v2.0)

### Penelope 1.0 (V1-001 bis V1-100)
- **V1-001..V1-010 (Kern & Stabilität):** RAII-Drop-Guards (`clusters.rs`), LTP v1 Framing, Zip-Bomb-Cap, Content-Addressed Store, `journal.ltp` Crash-Recovery, Merkle-Abstammung, zustandslose Worker-Resets, Fail-Closed `UtisShield`, gebundene `mpsc`-Pipeline, Hop-Limit & ACK.
- **V1-011..V1-020 (Dreieck & Module):** Aktivierung von `budget.rs`, `cascade.rs`, `sisyphus.rs`, `speculate.rs`, 2-Versuch-Test-Eskalation, `TriangleMetrics`, `penelope triangle status|bench|simulate`, ≥ 50k Frames/s Durchsatz-Gate, `local:utis`/`telemach`/`nostos` Slots, Desktop `triangle_*`-Commands.
- **V1-021..V1-030 (Desktop UI & Streaming):** Doppelschicht-Composer mit Border-Beam/Shimmer, gepinnte Chat-Timeline & Live-Token-Zähler, Rauten-Indikatoren & 2-Segment-Artefakte, Graph-Memory-Einsparung & Wegpunkt-Merge, `content-visibility`/Poller-Pausierung, rAF Delta-Batching, Factory-Canvas rAF-Throttling, Live Dreieck HUD, Inline-Ask-UI, Chromium QA.
- **V1-031..V1-040 (Abtrennbare Blobs):** `↗ Lösen`/Drag-Out-Schwelle, frei verschieb-/größenskalierbare Floating Blobs, Spring-Animation, Orb-Minimize-Modus, Re-Dock, native Tauri Pop-Outs (`blob_window_open`/`close`), `agent_id`-Validierung & Cap 8, `capabilities/blob-popout.json`, Clean-Close bei `"main"`-Exit, `.penelope/agents-ui-state.json`.
- **V1-041..V1-050 (Website & Backend-Verbindung):** `website`-Sync + Laertes-Blue-Redesign, `feat/device-login` Portierung, bereinigte Django-Migrationen (`0005`/`0015`), scoped `allow_desktop=True`, `messages-api` `pen_desk_` + Moka-TTL-Clamping + Seal-Fix, `server-infrastructure` Compose/Caddy-Wiring, `cloud.rs` `pen_desk_`, asynchrones `logout`, `website_account_sync`/`cloud_connection_status`, `/api/v1/releases/latest` + CI.
- **V1-051..V1-060 (Cross-Platform Releases & Updater):** Global-only Update-Config, HTTPS + Host-Allowlist, Multi-Target-Archive-Extraction (`.tar.gz`/`.zip`), 5-Target `penelope` Release-Matrix, Apple `icon.icns` + PNGs, Tauri Release-Matrix (`.AppImage`/`.deb`/`.dmg`/`.msi`/`.exe`), `SHA256SUMS.txt`, CWV-Optimierung, 0-Warning Release-Builds, atomares `install && mv -f`.
- **V1-061..V1-070 (Lizenzen & Compliance):** Beseitigung `MIT`-Konflikt in `messages-api`, `gate/Cargo.toml`-Lizenz, Abgleich `penelope`/`Penelope-Desktop` `LICENSE`, Root-`LICENSE` für `website`, `server-infrastructure`, `coaa-protocol`, `pyproject.toml`-Metadaten (`panto-engine` Apache-2.0), BYOK-Red-Lines, strikte Datensatztrennung, Settings-"Über"-Abgleich.
- **V1-071..V1-080 (Sicherheit):** Tauri Handler/Build/Capability-Testparität, CSP-Escape-Schutz, Keychain-Vault-Pflicht, Utis-Privacy+PII-Gate, Symlink-Schutz, Repo-Config-Isolation, Django Rate-Limits, Constant-Time/Fail-Closed Gateway-Auth, Path-Traversal-Checks, binäre Frame-Größenlimits.
- **V1-081..V1-090 (Gedächtnis & Konsolidierung):** Token-Einsparungs-Audit, sichere Projekt-Wegpunkt-Zusammenführung, `map.json`/`paths.json`/`mapdb`-Sync, `skillcare` UI, reale Graph-/Konnektor-Persistenz, `ContextRef`-Hashes, einheitliche Statuspillen, Heading-geschützte Deduplizierung, Multi-Window UI-State, WAL-`mapdb` mit Fallback.
- **V1-091..V1-100 (QA & Auslieferung):** > 1.780 Rust-Tests (`penelope`), `clippy` 0 Warnungen, > 450 JS-Tests + `node --check`, 15+ Chromium E2E-Szenen inkl. Screenshots, Django Tests + Migration-Check, `messages-api` Cargo-Tests, Infra-Gateway-Tests, unabhängiges Diff-Critic-Review, 1 Commit pro Änderung, automatischer PR-Merge & sauberer `main`-Stand.

### Penelope 2.0 (V2-001 bis V2-050)
- **V2-001..V2-010 (COAA & Latent Bridges):** Native Rust COAA LoRA-Kassetten, Mode Gate (`>= 0,65`), On-Device Adapter-Merge (406 ms), Panto-Bridge v2 KV-/Aktivierungs-Übergabe, Per-Layer Rank-1-Routing, Idle Sleep-Cycle-Compiler, signierte Team-Bundles, Kassetten-Heatmap, LTP v2 `shm_open`/`mmap`-Frames (< 50 µs), Eval-Replay-Promotion-Gate.
- **V2-011..V2-020 (P2P Mesh & Cluster):** WireGuard/Noise-Mesh, `penelope-clusterd`-Discovery, Live-Multi-Node-LTP-Replikation, aktiver "Cluster"-Tab, spekulatives Worker-Quorum, Auto-Cloud-Bursting, CRDT-Offline-Whiteboard, LAN-Artifact-Cache, Job-Energie-/Kostenbudgets, Zero-Downtime Rolling Model Swap.
- **V2-021..V2-030 (Telemach-Web & Visual RLVR):** Produktives `Telemach-Web`, eingebaute Headless-Chromium SSIM/Kontrast-Verification-Loop, 3D/Canvas-Inspektor im Blob-Popout, Design-Token-Extraktion, Audio/Voice-Blobs, Opt-in Region-Capture über Utis, Diff-Time-Travel-Slider, automatische WCAG-AA-Checks, Multi-Monitor-Cockpit-Profile, WebGPU-Benchmark-Harness.
- **V2-031..V2-040 (Autonome Fabriken & Mobile):** iOS/Android Companion mit TOTP-Freigabe, Push-Nachrichten für `Ask`-Gates, Event-/Webhook-getriebene Cloud-Factories, Self-Healing Sleep-Cycle (Panto-Engine), Utis-isolierte WhatsApp/Telegram-Brücke, Hands-Free Voice-Coding, < 2s Auto-Sleep/Wake-VMs, Weekly-Changelog-Reports, Offline-Queue, Auto-GGUF/MLX-Quantisierungswahl.
- **V2-041..V2-050 (Enterprise & Verifikation):** TPM/Enclave Key-Attestierung, Org-RBAC-Policies, signierte SIEM/OTel Audit-Logs, Bubblewrap/MicroVM-Sandboxes, signiertes Marketplace-SDK, Branchen-DLP-Profile (DSGVO/HIPAA), Enterprise PR-Bots, Kostenstellen-Attribution, Air-Gapped On-Premise Bundle, formale `Kani`/Proptest Protokoll-Verifikation.
