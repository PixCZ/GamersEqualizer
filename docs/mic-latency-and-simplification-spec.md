# Snížení latence a zjednodušení mikrofonního řetězce: zadání k postupnému ověření

> **Stav (2026-12-01, dokončeno):** Úkol **A** přijat (Milestone 76), Úkol **B** zamítnut (ponecháno `25 / 15 / 10 ms`),
> Úkol **C** zamítnut (ponechán `Model::Full`), Úkol **D** přijat (Milestone 77), Úkol **E** zrušen.
> Kompletní naměřené výsledky jsou v `DEVLOG.md`.

Navazuje na větev `perf/mic-latency-and-dsp` (základní commit se 4 již ověřenými optimalizacemi:
explicitní AVX-512 / AVX2 FMA v `FastGruSeq64`, ISA-citlivý práh `m >= 32` pro `f16_weights`,
`realfft` + recyklace vstupního tenzoru v DPDFNetu a `sqrt` místo `hypot` v `silero_vad`).

Tento dokument popisuje **5 samostatných hypotéz (úkoly A–E)**, které je nejlepší řešit
**po jedné** (v samostatných sessions nebo izolovaně za sebou s vlastním commitem). Každý úkol
má jasné závislosti, příkazy pro ověření nad privátními nahrávkami v `test_data/private/` a přesná
kritéria pro přijetí nebo zahození.

Příkazy jsou pro PowerShell z kořene repozitáře. Dodržuj `AGENTS.md` a `.claude/rules/*.md`
(žádné `unwrap` / `expect` / `panic` / indexování v produkčním kódu, `// SAFETY:` u každého `unsafe`,
zarovnané Markdown tabulky, na konci každého ponechaného kroku celá brána
`powershell -NoProfile -ExecutionPolicy Bypass -File scripts/check.ps1`).

---

## 1. Pravidla a doporučené pořadí

1. **Hlas má absolutní přednost:** Žádný ponechaný krok nesmí nepozorovaně zhoršit zachování hlasu
   (konce slov, tiché slabiky, šepot, náběhy slov po pauze) oproti baseline níže. Kde změna přináší
   kompromis, musí být číselně doložený a schválený.
2. **Jeden úkol = jedna izolovaná větev nebo jeden samostatný commit:**
   - Pokud hypotéza neprojde (zhorší hlas nebo nepřinese slíbený zisk), vrať pracovní strom
     (`git checkout -- ...`), zapiš naměřená čísla do `DEVLOG.md` jako vyřazenou hypotézu a pokračuj dál.
3. **Závislosti a pořadí:**

| Pořadí | Úkol | Závisí na | Stav     | Hlavní cíl                                                         |
| ------ | ---- | --------- | -------- | ------------------------------------------------------------------ |
| 1      | A    | základ    | Přijat   | -10 ms latence zdarma na všech 3 denoiserech (lazy `FrameOutput`)  |
| 2      | B    | A         | Zamítnut | Ověřit lookahead brány u DFN3 (-15 ms) a DPDFNet (-10 ms) po A     |
| 3      | C    | nezávislý | Zamítnut | Otestovat `in_net` na `rnnoise2::Model::Little` (-31 % CPU, DLL)   |
| 4      | D    | nezávislý | Přijat   | Přeladit DPDFNet po Milestone 74 (koncovky slov a tiché slabiky)   |
| 5      | E    | nezávislý | Zrušen   | Rozhodnout a případně omezit `Sleep` / `Takeover` jen na DPDFNet   |

---

## 2. Referenční baseline (větev `perf/mic-latency-and-dsp`, Ryzen 7 9800X3D)

Naměřeno v `--release` po základních optimalizacích 1–4:

| Metrika                                                                       | Baseline (`perf/mic-latency-and-dsp`)                                                   |
| ----------------------------------------------------------------------------- | --------------------------------------------------------------------------------------- |
| `cpu_breakdown_report` (AVX-512 f16): RNNoise / `in_net` / `out_net` / Silero | `0.26 / 0.51 / 0.15 / 0.10 %`                                                           |
| `cpu_breakdown_report` (AVX-512 f16): DFN3 sám / celý řeč / celý klávesy      | `1.64 / 2.79 / 2.53 %`                                                                  |
| `cpu_breakdown_report` (AVX-512 f16): DPDFNet sám / celý řeč / celý klávesy   | `6.68 / 7.79 / 7.68 %`                                                                  |
| `cpu_breakdown_report` (AVX2 f16): DFN3 sám / DPDFNet sám / Silero            | `1.85 / 8.03 / 0.09 %`                                                                  |
| `dpdfnet::op_profile_report` `opt f16` (AVX-512 / AVX2)                       | `672.3 µs (6.72 %) / 937.6 µs (9.38 %)`                                                 |
| `private_report` DFN3 auto+la (-20 / -45 / -30 dBFS)                          | `0.9/0.4 [27.2] 2.93/2.50` \| `2.4/1.4 [20.0] 2.96/2.61` \| `5.2/1.4 [21.3] 2.94/2.23`  |
| `private_report` DPDFNet auto+la (-20 / -45 / -30)                            | `2.1/0.0 [50.3] 2.87/2.63` \| `3.0/0.0 [53.4] 3.00/2.68` \| `11.3/0.4 [48.4] 2.66/2.39` |
| `private_report` RNNoise auto+la (-20 / -45 / -30)                            | `0.3/0.0 [14.0] 3.18/2.06` \| `0.3/0.0 [13.6] 3.07/2.41` \| `0.9/0.0 [12.1] 2.89/1.90`  |
| `private_report` keys only -20 dBFS (auto+la)                                 | DFN3 `1.2 %`, DPDFNet `0.0 %`, RNNoise `0.6 %`                                          |
| `near_pause_report` (pauses / > 6 dB / > 15 dB / tails)                       | DFN3 `21.3 / 7.8 / 3.4 / 21.6 %` \| DPDFNet `48.4 / 11.5 / 6.2 / 71.7 %` \| RNNoise `12.1 / 2.8 / 0.5 / 1.0 %` |
| `whisper_gate_report` (whisper under closed gate, Silero on)                  | DFN3 `2 %`, DPDFNet `2 %`, RNNoise `2 %`; keys `100 %`                                  |
| `leveler_report` gain at 84 s (0 dB vstup)                                    | RNNoise `+7.1`, DFN3 `+7.1`, DPDFNet `+7.4 dB`                                          |

---

## 3. Úkol A — Lazy `FrameOutput` (-10 ms latence na všech denoiserech)

**Motivace:**
`EchoCanceller3` (`crates/gamersequalizer-mic-chain/src/aec3.rs`) při standardních 480vzorkových
blocích (10 ms, což `audiodg.exe` posílá na 48 kHz téměř vždy) nepřidává žádnou frontu navíc a 10ms
buffer zapne až při jiné velikosti bloku. Naproti tomu všechny 3 denoisery (`rnnoise.rs`,
`deepfilter.rs`, `dpdfnet.rs`) používají `FrameOutput` (`crates/gamersequalizer-mic-chain/src/frame_fifo.rs`),
který bezpodmínečně předplní 480 nul (10 ms mrtvé latence).

**Očekávaný výsledek (na 480vzorkových blocích):**
- RNNoise: `20 ms -> 10 ms` (-50 %)
- DeepFilterNet 3: `40 ms -> 30 ms` (-25 %)
- DPDFNet: `60 ms -> 50 ms` (-17 %)

**Co prověřit a upravit:**
1. Prozkoumat `crates/gamersequalizer-mic-chain/src/frame_fifo.rs`, `ai_denoiser/rnnoise.rs`,
   `ai_denoiser/deepfilter.rs`, `dpdfnet.rs` a `ai_denoiser/mod.rs` (konstanty `*_LATENCY_SAMPLES`,
   `output_lead_samples`, `sleep.delay`, `mute_left`, `ClickRescue` zarovnání a `test_measured_latency_matches_constants`).
2. Navrhnout `FrameOutput` (případně per-engine režim) tak, aby:
   - při blocích, které jsou násobkem `hop` (`480`) a vstupní buffer je zarovnaný, nedržel zbytečný
     priming (0 ms navíc);
   - při prvním bloku jiné velikosti (např. `441`, `96`, `144`) plynule a jednorázově přepnul na
     primovaný režim (+1 `hop`), stejně jako `EchoCanceller3::buffered`, bez alokace na RT vlákně;
   - `output_lead_samples()` a `latency_samples()` přesně odpovídaly aktuálnímu stavu (kvůli `VoiceLeveler`,
     bráně, `ClickRescue`, `Takeover` i `LatencyMeter`).
3. Zkontrolovat všechny testy na nestandardní velikosti bloků (`441`, `480`, `96`, `144`), zarovnání
   `ClickRescue` (rozdíl latencí DFN3 vs RNNoise zůstává `30 - 10 = 20 ms`, stejně jako `40 - 20 = 20 ms`),
   a hlavně chování **RNNoise + brány** po zkrácení předstihu o 10 ms (s `Silero` 32 ms chunkem!).

**Příkazy pro měření:**
```powershell
cargo test -p gamersequalizer-mic-chain --release --lib
cargo test -p gamersequalizer-mic-chain --release private_report -- --ignored --nocapture
cargo test -p gamersequalizer-mic-chain --release near_pause_report -- --ignored --nocapture
cargo test -p gamersequalizer-mic-chain --release whisper_gate_report -- --ignored --nocapture
cargo test -p gamersequalizer-mic-chain --release scenario_report -- --ignored --nocapture
cargo test -p gamersequalizer-mic-chain --release click_report -- --ignored --nocapture
cargo test -p gamersequalizer-mic-chain --release leveler_report -- --ignored --nocapture
cargo test -p gamersequalizer-mic-chain --release chain_report -- --ignored --nocapture
```

**Kritérium přijetí:**
- Latence naměřená `LatencyMeter` / `test_measured_latency_matches_constants` klesne přesně o 10 ms
  na 480vzorkových blocích pro všechny 3 modely a zůstane deterministická i na `441 / 96 / 144`.
- Nulové zhoršení v `private_report`, `near_pause_report`, `whisper_gate_report`, `scenario_report`
  a `chain_report` (pokud RNNoise při 10 ms ztratí náběhy slov pod bránou, ověřit v Úkolu B úpravu
  `RNNOISE_LOOKAHEAD_SAMPLES`, nebo případně nechat 10 ms jen pro těžké modely / upravit lookahead).
- Projít `scripts/check.ps1` a zapsat výsledek do `DEVLOG.md`.

---

## 4. Úkol B — Lookahead brány pro DFN3 a DPDFNet (závisí na Úkolu A)

**Motivace:**
Na dnešním kódu přidal lookahead brány (`DF_LOOKAHEAD_SAMPLES = 15 ms`, `DPDF_LOOKAHEAD_SAMPLES = 10 ms`)
v `private_report` jen `0.0–0.4 %` tichých slabik u DFN3 a `0.0–0.2 %` u DPDFNet za cenu +15 ms / +10 ms
latence navíc (protože vlastní latence modelu už dává `in_net` i `Silero` značný náskok).

**Co ověřit (až po Úkolu A!):**
1. Po zkrácení vlastní latence modelů v Úkolu A (DFN3 30 ms, DPDFNet 50 ms, RNNoise 10 ms) změřit mřížku
   lookaheadu:
   - DFN3: `0 ms`, `5 ms`, `10 ms`, `15 ms`
   - DPDFNet: `0 ms`, `5 ms`, `10 ms`
   - RNNoise: `15 ms`, `20 ms`, `25 ms` (kvůli zkrácení RNNoise z 20 na 10 ms v Úkolu A)
2. Zkontrolovat nejen `private_report`, ale i `scenario_report` (náběhy slov po pauze),
   `whisper_gate_report` (šepot bez i se Silerem), `near_pause_report` a `keyboard_call_report`.
3. Zkontrolovat dopad v UI (popisky v `ui/tab_mic.rs`, `i18n_cs.rs`), pokud by pro některý model byl
   lookahead 0 ms (aby přepínač v UI nelhal).

**Kritérium přijetí:**
- Snížit lookahead jen tam, kde žádný z reportů (`private_report`, `scenario_report`,
  `whisper_gate_report`, `near_pause_report`) nezhorší záchyt náběhů, tichých slabik ani šepotu.
- Pokud se po Úkolu A ukáže, že DFN3 při 30 ms už 10–15 ms lookahead potřebuje (kvůli 32ms oknu Silera),
  hodnotu ponechat a zapsat do `DEVLOG.md` s čísly.

---

## 5. Úkol C — `in_net` na `rnnoise2::Model::Little` (CPU a velikost APO DLL)

**Motivace:**
`in_net` v `crates/gamersequalizer-mic-chain/src/ai_denoiser/voice.rs` používá `rnnoise2` výhradně
pro `voice_probability` (vstupní VAD pro bránu a `level_key` pro leveler). Na tomto PC stojí:
- `Model::Full` `voice_probability`: `51.2 µs` (`0.51 %` jádra)
- `Model::Little` `voice_probability`: `35.1 µs` (`0.35 %` jádra, **-31 %**)
- Navíc `Model::Little` blob je zhruba 4× menší než `Model::Full` (výrazná úspora velikosti APO DLL
  a cache footprintu při `COLD_CACHE=1`).

**Co prověřit:**
1. V `crates/ports/rnnoise2/Cargo.toml` a `crates/gamersequalizer-mic-chain/Cargo.toml` ověřit feature
   flagy (aby při použití `Little` nešel do binárky zbytečně `Full` blob, a `rnnoise2` testy dál běžely).
2. Dočasně přepnout `VoiceNet::new_input()` na `Model::Little` a změřit **celou** sadu detektorových
   a kvalitativních reportů proti baseline:
   ```powershell
   cargo test -p gamersequalizer-mic-chain --release private_report -- --ignored --nocapture
   cargo test -p gamersequalizer-mic-chain --release near_pause_report -- --ignored --nocapture
   cargo test -p gamersequalizer-mic-chain --release whisper_gate_report -- --ignored --nocapture
   cargo test -p gamersequalizer-mic-chain --release scenario_report -- --ignored --nocapture
   cargo test -p gamersequalizer-mic-chain --release keyboard_call_report -- --ignored --nocapture
   cargo test -p gamersequalizer-mic-chain --release leveler_report -- --ignored --nocapture
   cargo test -p gamersequalizer-mic-chain --release leveler_key_report -- --ignored --nocapture
   cargo test -p gamersequalizer-mic-chain --release echo_gate_report -- --ignored --nocapture
   cargo test -p gamersequalizer-mic-chain --release capture_replay_report -- --ignored --nocapture
   cargo test -p gamersequalizer-mic-chain --release cpu_breakdown_report -- --ignored --nocapture
   $env:COLD_CACHE='1'; cargo test -p gamersequalizer-mic-chain --release cpu_breakdown_report -- --ignored --nocapture
   ```
3. Změřit i velikost `gamersequalizer_apo.dll` (`--profile apo` a `--profile apo-dist`).
4. Zvláštní pozor na:
   - falešná otevření brány na samotných klávesách (`keys only -20 dBFS`, `echo_gate_report`);
   - učení leveleru za aktivním AEC3 a při šepotu (`leveler_key_report`, `leveler_report`);
   - probouzení uspaného těžkého modelu na pokojovém šumu.

**Kritérium přijetí / zahození:**
- Přijmout jen pokud `Little` nezhorší žádnou hlasovou metriku ani falešná otevření brány/leveleru
  (případně po ověřeném doladění prahů `open / keep / LEVEL_PROB` bez regresí).
- Pokud `Little` častěji spouští bránu na klávesách nebo hůř slyší tiché slabiky, hypotézu čistě
  zahodit a zapsat výsledky do `DEVLOG.md`.

---

## 6. Úkol D — Přeladění DPDFNetu po opravě z Milestone 74

**Motivace:**
V Milestone 74 (`4ec3629`) se opravila chyba, kdy `tract` přenášel stav frekvenčních GRU v DPDFNetu
mezi snímky. `DEVLOG.md` v Milestone 74 výslovně upozornil, že starší prahy a čísla pro DPDFNet jsou
neaktuální. Dnešní měření ukázalo:
- v `private_report` při `-30 dBFS / SNR -10 dB`: DPDFNet ztrácí `11.3 %` tichých slabik (DFN3 `5.2 %`),
  přitom v pauzách tlumí `48.4–53.4 dB` (DFN3 jen `20–27 dB`);
- v `near_pause_report`: DPDFNet ztrácí `71.7 %` koncovek slov > 6 dB (DFN3 `21.6 %`) a `11.5 %`
  řeči > 6 dB (DFN3 `7.8 %`).

**Co prověřit:**
1. Zkontrolovat mapování `strength -> atten_lim` pro DPDFNet (`crates/gamersequalizer-mic-chain/src/ai_denoiser/mod.rs`
   / `dpdfnet.rs`) a otestovat mřížku `atten_lim` / výchozí síly (případně lehčí dry-mix nebo jinou
   křivku `DF_MIN_ATTEN_DB .. DF_MAX_ATTEN_DB` pro DPDFNet).
2. Ověřit, jestli DPDFNet při slabém hlasu (`-45` / `-58 dBFS`) nepotřebuje pre-gain (v M74 prošel
   quiet voice test na `-0.1 dB`, ale zkontrolovat chování pod šumem/klávesami na `-45 dBFS`).
3. Změřit dopad v:
   ```powershell
   cargo test -p gamersequalizer-mic-chain --release private_report -- --ignored --nocapture
   cargo test -p gamersequalizer-mic-chain --release near_pause_report -- --ignored --nocapture
   cargo test -p gamersequalizer-mic-chain --release click_report -- --ignored --nocapture
   cargo test -p gamersequalizer-mic-chain --release strength_report -- --ignored --nocapture
   cargo test -p gamersequalizer-mic-chain --release whisper_gate_report -- --ignored --nocapture
   cargo test -p gamersequalizer-mic-chain --release leveler_report -- --ignored --nocapture
   ```
   A případně porovnat i 48 kHz SIGMOS a poslechové WAVy z `test_data/private/out/`.

**Kritérium přijetí:**
- Výrazné snížení ztráty koncovek slov (`near_pause_report`, z `71.7 %` výrazně dolů) a tichých
  slabik při `-30 dBFS / -10 dB` (`11.3 %` dolů) při zachování jasně lepšího útlumu pauz a DNSMOS
  OVRL než má DFN3.

---

## 7. Úkol E — Zjednodušení `Sleep` / `Takeover` pro DFN3 (architektonické rozhodnutí)

**Motivace:**
Stavový automat usínání těžkého modelu do RNNoise (`sleep.asleep`, `Takeover`, `note_activity`,
`floor_segments`, `mute_left`, `STAND_IN_WARMUP_SAMPLES`) v `crates/gamersequalizer-mic-chain/src/ai_denoiser/mod.rs`
vznikl v době, kdy DFN3 bral násobně víc CPU. Dnes bere:
- DFN3 v pauzách (když nespí, bez `ClickRescue`): ~`2.3 %` jádra (v tichu se spánkem ~`0.9 %` jádra —
  rozdíl jen ~`1.4 %` jednoho jádra).
- DPDFNet v pauzách: ~`7.7 %` jádra (úspora spánkem ~`6.8 %` jádra — tady spánek dává jasný smysl).

**Co zvážit a změřit:**
1. Změřit přesný rozdíl CPU v tichu (warm + `COLD_CACHE=1` + případně notebook bez AVX-512) mezi
   DFN3 se spánkem vs. DFN3 vždy bdělým (s vypínáním `ClickRescue` po 2 s ticha jako dnes).
2. Zkontrolovat, kolik logiky a jaká rizika (probouzecí artefakty, 300ms warmup RNNoise, náhlé
   přechody při šepotu) by zmizelo, kdyby `Sleep` běžel jen pro `DenoiseModel::DpdfNet`, vs. jaký je
   dopad na spotřebu baterie na notebooku (Ryzen 5 7530U).
3. Teprve po změření na obou strojích (desktop + případně notebook přes `scripts/cpu-bench-package.ps1`)
   rozhodnout, jestli spánek pro DFN3 nechat, nebo omezit jen na DPDFNet.

---

## 8. Kontrolní seznam před sloučením do `main`

- Každý ponechaný úkol má vlastní commit a krátký záznam v `DEVLOG.md` (včetně vyřazených variant).
- `powershell -NoProfile -ExecutionPolicy Bypass -File scripts/check.ps1` projde bez varování.
- Před nasazením živě do `audiodg.exe` ověřit po uchu na reálném mikrofonu (zejména po Úkolu A a D).
