# Penelope / Laertes Benchmark & Token-Ersparnis-Bericht (2026-12-11)

Dieses Dokument hält die **direkt gemessenen** Laufzeitergebnisse vom 11. Dezember 2026 auf dem lokalen System fest (keine extrapolierten Marketing-Schätzungen). Alle Läufe erfolgten isoliert gegen den aktiven Cloud-Provider (`opencode` / `deepseek-v4.1-flash`) sowie die beiden lokalen Modellserver (`nostos` auf `127.0.0.1:11435` [CPU, 4-bit, `ctx=4096`] und `telemach` auf `127.0.0.1:11436` [CUDA, 4-bit, `ctx=4096`]).

---

## 1. 4-Wege-Benchmark (`penelope triangle run` vs. `penelope ask` Monolith)

**Aufgabe:** 3 Fehler in einer kompakten `ledger.py` beheben, geprüft gegen eine unabhängige 8-Test-Suite (`python3 -m unittest -v test_ledger.py`; Ausgangszustand: 2/8 bestanden).

| Variante | Tests bestanden | Wall-Time | Cloud-Tokens | Lokal-Tokens | Orchestrator | Telemach | Nostos | Retries / Eskalationen | Cloud-Ersparnis vs. Monolith |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `var1_all_cloud` (Triangle Cloud) | **8 / 8** | **23.52 s** | **6,047** | 180 | 1,018 | 2,845 | 2,184 | 1 / 1 | **97.7 %** (`255,482` Tok gespart) |
| `var2_hybrid_tele_nostos` (Telemach + Nostos lokal) | 2 / 8 *(Gate-Lücke, s. u.)* | 21.54 s | 879 | 1,433 | 879 | 900 | 353 | 0 / 0 | *(99.7 % theoretisch, fachlich nicht bestanden)* |
| `var3_hybrid_nostos_only` (Nostos lokal) | 2 / 8 *(Gate-Lücke, s. u.)* | 73.35 s | 922 | 1,677 | 922 | 1,035 | 462 | 0 / 0 | *(99.6 % theoretisch, fachlich nicht bestanden)* |
| `var4_monolith` (`penelope ask --json`, Solo-Cloud) | **8 / 8** | 71.88 s | **261,529** (`257,414` in + `4,115` out) | 0 | 261,529 | 0 | 0 | – | Baseline (0.0 %) |

### Ehrliche Diagnose der LTP-v1-Schwächen (`var2` & `var3`)
- **`var1_all_cloud` überzeugt bei bestandenem Qualitätsziel:** Alle **8 / 8** Unittests bestanden bei **97.7 % weniger Cloud-Tokens** (`6,047` vs. `261,529`) und **3.06x schnellerer Laufzeit** (`23.52 s` vs. `71.88 s`).
- **Warum `var2` und `var3` auf 2/8 stehen blieben (`LTP v1` Bug):**
  1. `penelope triangle run` (`LiveWorkerBackend` in `core/src/triangle/pipeline.rs`) führte ohne explizites `--check` keinen deterministischen Testlauf auf Platte durch, sondern ließ `nostos_verify` den Patch rein textuell prüfen (`!text.contains("fail")`). Das 4-bit-Modell winkte den unvollständigen Patch mit `passed = true` durch, wodurch weder ein lokaler Retry noch die Cloud-Eskalation ausgelöst wurden.
  2. Selbst bei gesetztem `--check` schrieb `LiveWorkerBackend::nostos_verify` den vorgeschlagenen Patch zuvor nicht auf die Zieldatei.
  3. Ganze Dateien in einem Call erzeugen bei kleinen 1.5B-Modellen Auslassungen (z. B. fehlte bei `var2` die Funktion `invoice_total_cents`).

---

## 2. Einzel-Slot-Fähigkeit von lokalem Telemach (`127.0.0.1:11436`)

Direkter HTTP-Test gegen `http://127.0.0.1:11436/v1/chat/completions` für einen einzelnen Funktions-Slot (`apply_discount`):
- **Mit Assistant-Prefill:** `prompt_tokens = 66`, `completion_tokens = 50`, `finish_reason = "stop"`, syntaktisch und fachlich korrekter Funktionsrumpf inkl. `ValueError`-Check und `round(...)`.
- **Ohne Prefill:** `prompt_tokens = 51`, `completion_tokens = 77`, `finish_reason = "stop"`, ebenfalls korrekter Rumpf.

**Erkenntnis:** Telemach ist auf **Single-Slot-Aufgaben** schnell und präzise, scheitert aber an Multi-Funktions-Dumps oder fehlerhafter AST-Patch-Integration.

---

## 3. Live Multi-File LTP-v2-Durchlauf (`live_multifile_ltp_v2_integration`)

Ausgeführt gegen den 3-Modul-DAG (`models.py -> storage.py -> service.py`) mit echtem Py-Compile + Unit-Gate:
- **Cloud-Tokens:** `7,257` (`orchestrator_tokens = 3,847`, `cloud_worker_tokens = 3,410`)
- **Lokal-Tokens (Telemach):** `501`
- **Ersparnis gegen v2-Monolith-Baseline (`56,977`):** `49,720` Tokens (`87.3 %`)
- **LTP-Transport:** `p50 = 77.69 µs`, `p99 = 91.25 µs`, `packet_loss_count = 0`, Laufzeit `49.89 s`
- **Aufgedeckter Produktiv-Bug:** `0 / 3` DAG-Module bestanden, `syntax_rollbacks = 4`, `escalated_slots = 2` auf `models.py` (`Task.format_line` blieb `pass` -> `AssertionError`). Alle 4 Patch-Versuche wurden wegen eines Patcher-/Slot-Bugs zurückgerollt. *(Behoben in der anschließenden Bugfix-Runde und unten mit dem Nachtest belegt.)*

---

## 4. Roher LTP-Transport- & Ökosystem-Kontext-Benchmark

- **`penelope triangle bench --frames 5000 --json`:**
  - Raw Codec: `831,962 frames/s` (`6.01 ms`)
  - Bounded MPSC Pipe: `776,431 frames/s` (`6.44 ms`)
  - Disk-Synced Merkle Journal (25 Frames): `69,944 frames/s` (`0.36 ms`)
  - Latenz: `p50 = 1.17 µs`, `p99 = 1.30 µs`, `packet_loss_count = 0`
- **RepoMap / 1-Hop Context Budget:**
  - Gesamter Rust-Core (`Laertes/penelope/core/src`): `150` `.rs`-Dateien, `6,646,030` Bytes (`~1,661,507` Tokens Äquivalent).
  - Allein das `triangle/`-Subsystem (`14` Dateien): `302,768` Bytes (`~75,692` Tokens).
  - Ein gezielter `1-Hop`-Subgraph (`one_hop_token_cap = 1,500`) reduziert den Kontext je Worker-Call auf **< 2 %** des Subsystem-Umfangs bzw. **< 0.1 %** des Gesamt-Core.

---

## Fazit für Website & Produktkommunikation
1. **Ehrliche Top-Zahl für funktionierende Läufe:** **97.7 % Cloud-Token-Ersparnis** im verifizierten 8/8-Triangle-Durchlauf (`6,047` vs. `261,529` Monolith-Tokens) bzw. **> 87–98 %** nur dort, wo harte deterministische Test-Gates (`run_slot_test`, `run_module_gate`) tatsächlich grün laufen.
2. **Kein Cherry-Picking ohne Gate:** Hybride Läufe ohne echtes Test-Gate (`var2`/`var3` im v1-CLI) zeigen nur scheinbare 99.6–99.7 % Ersparnis bei 2/8 Tests — solche Werte dürfen **nicht** als bestandene Ersparnis beworben werden.
3. **Konsequenz:** Sowohl das LTP-v1-CLI (`LiveWorkerBackend`) als auch der LTP-v2-AST-Patcher (`ast_patch.rs` / `slots.rs` / `repair.rs`) werden gehärtet und anschließend erneut gemessen.

---

## 5. Nachtest nach Bugfixes (LTP v2, `slots.rs`, `escalation.rs`, Multi-Blob Team-Chat)

Nach Behebung der Python-Signatur-Normalisierung (`slots.rs`: erzwungener `:`), Anhebung des Retry-/Escalation-Budgets (`.max(2048)`) und automatischem `Orchestrator`-Fallback bei leeren `CloudWorker`-Completions (`escalation.rs`):

- **`live_multifile_ltp_v2_integration` (`models.py -> storage.py -> service.py`):**
  - **Ergebnis:** **BESTANDEN** in `50.15 s` (`3 / 3` DAG-Module, `3 / 3` Gates bestanden, `3` Git-Checkpoints).
  - **Slot-Statistik:** `8 / 8` Funktions-Slots lokal durch **Telemach** gelöst (`local_slots_passed = 8`, `micro_repaired_slots = 1`, `escalated_slots = 0`, `syntax_rollbacks = 0`).
  - **Tokens:** `4,890` Cloud-Tokens + `2,544` Lokal-Tokens vs. `56,977` Monolith-Baseline (**`91.4 %` Cloud-Ersparnis**).
- **`penelope triangle build --overwrite --json` (`ledger.py`-Einzelaufgabe):**
  - **Ergebnis:** `1 / 1` DAG-Node mit Git-Checkpoint `625064b`, `0` Syntax-Rollbacks, `0` Abbrüche trotz leerer `CloudWorker`-Antwort durch `Orchestrator`-Fallback (`local_slots_passed = 2`, `escalated_slots = 2`, `cloud_tokens_used = 5,209` -> **`90.9 %` Cloud-Ersparnis**).
  - **Offene Einschränkung:** Ohne externes `--check`-Gate prüft `triangle build` die vom `Orchestrator` erzeugten per-Slot-Tests statt der externen `test_ledger.py`; gegen die externe Suite bestanden `5 / 8` Tests (`invoice_subtotal` ohne Negativ-Check und Rundungsreihenfolge `1074` vs `1075`).
- **`penelope triangle run --check "python3 -m unittest test_ledger.py"` (LTP v1 `--check`-Härtung):**
  - **Ergebnis:** `LiveWorkerBackend::nostos_verify` wendet Kandidaten-Patches nun im Check-Lauf an, erkennt fehlschlagende Unit-Tests zuverlässig, rollt defekten Telemach-Code sauber zurück und eskaliert an den `Orchestrator` (`5,366` Cloud-Tokens -> `90.6 %` Ersparnis; `p50 = 70.89 µs`, `p99 = 103.28 µs`). Da LTP v1 den Orchestrator-Patch nur als Vorschlag (`patch`-Feld) zurückgibt und nicht auf Platte schreibt, bleibt für produktive Multi-File-Schreibläufe **LTP v2 (`plan_and_run_v2`)** maßgeblich.
- **Multi-Blob Shared Team-Chat (`teams run squad`):**
  - **Ergebnis:** Alle 3 Blobs (`arch`, `coder`, `reviewer`) im Team `squad` kommunizierten sequenziell und persistent in `.penelope/teams/squad/chat.krk` und `chat.md` (`done = true`, `rounds = 1`, `tokens_in = 20,139`, `tokens_out = 1,317`, `eur = 0.00153939`).

---

## 6. Externes `--check`-Gate & `cargo test` Rust-Gate (`v2-897025`)

Nach Nachrüstung von `--check CMD` in `penelope triangle build` (`LtpV2Config::external_check_cmd` + `run_module_gate_with_check`), `cargo test --offline --no-fail-fast` im Rust-Gate (`repair::verify_non_python_module`), sowie Fixing dreier realer Pipeline-Bugs beim Live-Lauf (Multi-Line Python `def`-Signatur-Depth in `ast_patch::splice_python_slot` / `slots::normalize_slot_code`, `self.assert*`-Harness in `execute_python_test`, Vorrang von `--check CMD` vor `module_integration_test` in `gate.rs` + Übergabe von `existing_sources` bei `--overwrite`):

- **`penelope triangle build --overwrite --check "python3 -m unittest test_ledger.py" --json ...`:**
  - **Ergebnis:** **BESTANDEN — `8 / 8` Tests grün (`OK`, `0.001 s`)**, Git-Checkpoint `2272b27`, Contract-Hash `71e1361c0158...`, `0` Syntax-Rollbacks, `0` Paketverluste.
  - **Slot- & Gate-Aufteilung:** `3` Slots beim ersten Versuch lokal bzw. im Provider-Split gelöst (`invoice_subtotal`, `apply_discount`, `compute_tax`); der anspruchsvollere Rundungs-Slot (`invoice_total_cents`) scheiterte zuerst im externen `--check`-Gate und wurde per gezielter Single-Slot-Eskalation auf **`8 / 8`** Tests geheilt (`gates 1/1`, `escalated_slots = 2`).
  - **Tokens (Cloud-Fallback ohne aktiven lokalen Telemach-GPU-Server):** `9,322` Cloud-Tokens (`4,130` Orchestrator + `2,217` Telemach-Provider-Fallback + `2,975` CloudWorker) vs. `56,977` Monolith-Baseline (**`83.6 %` Cloud-Ersparnis** — mit lokal laufendem Telemach entfällt der Telemach-Cloud-Anteil).
- **Rust-Gate-Verifikation (`verify_non_python_module_runs_real_cargo_test_on_rust_crate`):**
  - Verifiziert deterministisch gegen eine temporäre Cargo-Crate: grüner `cargo check` bei fehlschlagendem `#[test]` schlägt jetzt hart im Modul-Gate fehl (`passed = false`) statt still durchzuwinken.
