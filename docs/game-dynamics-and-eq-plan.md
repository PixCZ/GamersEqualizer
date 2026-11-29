# Specifikace & handoff: Herní dynamika, stereo DSP, intenzita presetů a SquigLink

Výzkumný podklad a implementační plán připravený k přímé implementaci v další session. Respektuje
architekturu GamersEqualizeru: **žádná virtuální zvukovka, žádný kernel driver, žádný síťový kód,
nulové alokace v RT vlákně, `catch_unwind` v APO**.

---

## Přehled fází a závislostí

| Fáze | Oblast                                        | Změna APO / SHM | Klíčové soubory                                                     |
| ---- | --------------------------------------------- | --------------- | ------------------------------------------------------------------- |
| A    | SquigLink kompatibilita                       | Ne              | `output_eq/autoeq.rs`, `ui/tab_headphones/autoeq_wizard.rs`         |
| B    | Intenzita herních presetů                     | Ne              | `output_eq/settings.rs`, `output_eq/publish.rs`, `ui/tab_eq.rs`     |
| C    | Stereo DSP a herní dynamika (offline prototyp)| Ne              | `common/src/game_dynamics.rs`, `common/examples/game_dyn_sim.rs`    |
| D    | Game Leveller + Stereo Enhancer v APO a UI    | Ano (1× bump)   | `common/src/shm/`, `apo/src/stream.rs`, `output_eq/`, `ui/tab_eq.rs`|

Doporučené pořadí: **A + B** (rychlý PR bez reinstalace APO) → **C** (offline poslech a ladění na
WAV v `test_data/private/`) → **D** (jeden společný bump `shm_version!` 25 → 26).

---

## Fáze A — SquigLink kompatibilita (bez změny APO/SHM)

### Zjištění z průzkumu kódu
- `crates/gamersequalizer-daemon/src/output_eq/autoeq.rs`:
  - `parse_parametric_eq` (ř. 43) a `parse_filter_line` (ř. 252) **už teď podporují** formát
    SquigLinku (`Preamp: ...`, `Filter N: ON PK|LSC|HSC|LSQ|HSQ|LP|HP|NO Fc ... Hz Gain ... dB Q ...`,
    čárky i tečky).
  - **Co chybí č. 1 — `scan_downloads` (ř. 178–205):** dnes bere jen soubory s
    `name.contains("parametriceq")`. SquigLink exportuje soubory pojmenované typicky
    `filters.txt`, `<Model> Filters.txt` nebo `<Model> EQ.txt`, takže je průvodce v `Downloads`
    vůbec nenajde.
  - **Co chybí č. 2 — `review_file` (`autoeq_wizard.rs` ř. 420–423):** výchozí název profilu
    odřezává jen `" ParametricEQ"` a `" FixedBandEQ"`, ne `" Filters"` / `" EQ"`.
  - **Co chybí č. 3 — `step_web_download` (`autoeq_wizard.rs` ř. 102–113):** nabízí tlačítko jen
    na `https://autoeq.app`.

### Konkrétní změny
1. **`output_eq/autoeq.rs`:**
   - V `scan_downloads` pro čerstvé `.txt` soubory (≤ 64 KB), které neobsahují `parametriceq` /
     `graphiceq` / `fixedbandeq`, nakouknout do začátku souboru (první ~2 KB): pokud obsahuje
     `Filter` řádek parsovatelný přes `parse_filter_line` (a není to `GraphicEQ:`), zařadit do
     `scan.parametric_files`.
   - `check_file` (ř. 152): ověřit, že soubor bez `Preamp:` (`parsed.preamp_db == 0.0`) nevyvolá
     falešné varování (už dnes má podmínku `parsed.preamp_db != 0.0`, jen pokrýt testem).
   - Přidat unit testy pro SquigLink export (`filters.txt` bez `Preamp:`, `LSC`/`HSC` bez `Q`,
     detekce v `scan_downloads`).
2. **`ui/tab_headphones/autoeq_wizard.rs`:**
   - V `step_web_download` přidat vedle `Open autoeq.app` druhé tlačítko/odkaz na `squig.link`
     (`const SQUIGLINK_URL: &str = "https://squig.link";`, otevírá se přes `shell::open_url`) se
     stručnou poznámkou: *„Vyber sluchátka → záložka Equalizer → AutoEQ → Export“*.
   - V `review_file` očistit i přípony `" Filters"` / `" filters"` / `" EQ"`.
   - V `step_web_find` upravit čekací text, aby nezmiňoval jen `ParametricEQ.txt`.
3. **`i18n_cs.rs`:** doplnit překlady nových/upravených řetězců.

---

## Fáze B — Škála intenzity u herních presetů (bez změny APO/SHM)

### Zjištění z průzkumu kódu
- `output_eq/publish.rs` je jediné místo, které spojuje vrstvy pro:
  - graf + preamp (`recompute` ř. 87, `volume_change` ř. 99),
  - Output APO (`apply` ř. 49–69),
  - inverzi na Chat/Media streamech (`stream_eq` ř. 71–76, 129–140).
- **Důležitý detail v `ui/tab_eq.rs` (ř. 100–110):**
  - `band_editor` kreslí a edituje surové `profile.bands` (oranžová křivka + body), zatímco
    zelená křivka `Combined` pochází z `state.output_eq.result.combined_curve`.
  - Proto musí škálování být **nedestruktivní** (uložený profil zůstává 100 %), ale v legendě/pod
    grafem ukážeme jasný popisek, když `game_eq_intensity != 1.0`, aby uživatel viděl, proč je
    zelená kombinovaná křivka silnější/jemnější než oranžové body.

### Konkrétní změny
1. **`output_eq/settings.rs`:**
   - Přidat `pub game_eq_intensity: f32` s defaultem `1.0` (celý struct už má `#[serde(default)]`,
     takže stačí nastavit `1.0` v `Default::default()`).
   - Přidat helper `pub fn clamped_game_intensity(&self) -> f32 { self.game_eq_intensity.clamp(0.0, 1.5) }`.
2. **`output_eq/publish.rs`:**
   - Přidat pomocnou funkci `scale_game_bands(bands: &[BiquadBand], intensity: f32) -> Vec<BiquadBand>`:
     pro každé pásmo, kde `b.filter_type.uses_gain()` (`Peaking`, `LowShelf`, `HighShelf`),
     vynásobí `gain_db *= intensity` a zavolá `clamp_parameters()`. HP/LP/Notch nechá beze změny.
   - Použít ji v `recompute` (před `volume_change`) i v `apply` (před `expand_slopes` a
     `write_out_eq`). Protože `game_applied` jde rovnou do `stream_eq`, inverze na Chat/Media se
     přizpůsobí automaticky a bez dalšího kódu.
3. **`ui/tab_eq.rs`:**
   - Na kartě Game EQ (u `volume_row` na ř. 95–99) přidat řádek **Intenzita profilu**: slider
     `0%..=150%` (nebo `0.0..=1.5` zobrazovaný v procentech) + 3 rychlá tlačítka
     `60%` (*Jemná*), `100%` (*Normální*), `140%` (*Agresivní*).
   - Změna ukládá přes `state.output_eq_do(|eq, shm| eq.save_settings(shm))` (stejně jako
     `loudness_match` na ř. 316) — tím se automaticky promítne i do daemonu přes
     `out_settings_version`.
4. **Testy (`output_eq/publish.rs` nebo `output_eq/mod.rs`) & `i18n_cs.rs`:**
   - Test: `intensity = 0.0` vynuluje gain herní vrstvy (včetně `stream_eq` inverze), `1.5`
     škáluje jen `uses_gain()` pásma a respektuje `clamp_parameters()`.

---

## Fáze C — Stereo DSP a herní dynamika (offline prototyp v `common`)

### Návrh modulu `crates/gamersequalizer-common/src/game_dynamics.rs` (nebo `game_dynamics/`)

Postavit přesně po vzoru `crates/gamersequalizer-common/src/ducking/` (`tuning.rs` s makrem
`game_dyn_tuning!`, nulové alokace v `process`, deterministické unit testy) a znovupoužít
`BiquadCoefficients` / `BiquadCascade` z `crates/gamersequalizer-common/src/biquad.rs` a
`soft_limit` z `crates/gamersequalizer-common/src/limiter.rs`.

1. **`GameLeveller` (stereo-linked náhrada za Loudness Equalization):**
   - **Detektor úrovně:** sdílená obálka pro všechny kanály (max/RMS přes rámec), aby se **nikdy
     nerozbilo směrování kroků v L/R obrazu**.
   - **Noise-floor gate:** pod `noise_floor_db` (např. `-55 dBFS`) leveller nezvedá zisk (drží
     aktuální nebo plynule klesá k `0 dB`), takže ticho v menu nešumí.
   - **Komprese + makeup:** cílová úroveň `target_db` (např. `-20 dBFS`), maximální zdvih
     `max_boost_db` (`+5 / +9 / +12 dB` dle presetu), rychlý attack (`2 ms`) proti
     výstřelům/explozím, nastavitelný release (`90–250 ms`).
   - **Finální ochrana:** `soft_limit` z `limiter.rs`.
2. **`AdaptiveFootstepEq`:**
   - Jeden stereo peaking biquad (`footstep_freq_hz = 2800 Hz`, `Q = 1.0`, `gain_db` dle presetu),
     přimíchávaný podle hladké obálky `boost_env` (`attack ~2 ms`, `release ~100 ms`):
     - `boost_target = 1.0`, pokud je stereo peak pod prahem hlasitých událostí (`reject_thresh_db`
       kolem `-14 dBFS`) a nad noise floorem, jinak `0.0`.
     - Výstup: `x += (peaking(x) - x) * boost_env` — žádné přepočítávání biquad koeficientů za běhu.
3. **`StereoEnhancer` (pouze pro 2kanálové stereo, u jiného počtu kanálů pass-through):**
   - Mid/Side dekódování: `mid = 0.5 * (L + R)`, `side = 0.5 * (L - R)`.
   - **Bass Mono:** LR4 high-pass filtr na `side` (dvě kaskádované 2nd-order Butterworth HP sekce s
     `Q = 0.70710678`, default `100 Hz`) — vyčistí sub-basy do středu a zlepší čitelnost směru.
   - **Constant-loudness Width:** `side_gain = 1.0 + width_pct / 100.0`, `mid_gain = 2.0 - side_gain`
     (default jemný `+10 %`, v UI omezeno na `0..+30 %`, aby se neničila fáze).
   - Zpětné kódování `wet_l = mid + side`, `wet_r = mid - side`.
   - 0 ms latence, zanedbatelné CPU (~2 biquad sekce na jeden kanál `side`).
4. **Presety (`GameDynPreset`):**
   - `Off`: pass-through.
   - `Subtle`: jemný leveller (`max_boost +5 dB`, `release 250 ms`), bez adaptive EQ.
   - `Balanced`: střední leveller (`max_boost +9 dB`, `release 160 ms`) + jemný adaptive footstep
     boost (`+2 dB`).
   - `Competitive`: rychlý leveller (`max_boost +12 dB`, `release 90 ms`) + adaptive footstep boost
     (`+3.5 dB`).
5. **Offline simulátor (`crates/gamersequalizer-common/examples/game_dyn_sim.rs`):**
   - Po vzoru `crates/gamersequalizer-common/examples/duck_sim.rs`: načte stereo 48 kHz WAV,
     prožene `GameDynamics`, uloží výstupní WAV a vypíše statistiku (průměrný/max boost, max
     redukce, peak, CPU čas). Umožní poslechově doladit konstanty na reálných nahrávkách v
     `test_data/private/` ještě před zásahem do APO.

---

## Fáze D — Napojení do SHM, Stream APO, daemonu a UI

### Architektonické rozhodnutí: `StreamProcessor` (`stream.rs`), ne `OutputProcessor`
- Nelineární dynamiku nelze invertovat na Chat/Media streamech tak jako lineární biquad EQ.
- Umístění v `crates/gamersequalizer-apo/src/stream.rs` pouze pro `bus == StreamBus::Game`:
  - Řetězec v `StreamProcessor::process` (ř. 98–104):
    `process_eq` → **`process_game_dynamics`** → `duck` (Automatic ChatMix).
  - Discord (Chat), Spotify/prohlížeč (Media) a sidetone zůstanou 100 % nedotčené.
  - Při přepnutí `bus` mimo `Game`, při `master_bypass`, při výpadku `owner_live` nebo po mezeře
    `GAP_HNS` (500 ms, viz `ducking::GAP_HNS`) plynule vyfadovat (`STREAM_FADE_SECONDS`, stejný
    princip jako `EqFade` v `crates/gamersequalizer-apo/src/eq_fade.rs`) a resetovat stav obálek.

### Checklist souborů pro jediný bump `shm_version!` (25 → 26)
1. **`crates/gamersequalizer-common/src/shm/mod.rs`:**
   - Zvednout `shm_version!` z `25` na `26`, aktualizovat `SHM_LAYOUT_SIZE`.
   - Přidat `pub const GAME_DYN_SLOTS: usize = 32;` (po vzoru `DUCK_TUNE_SLOTS = 48`).
2. **`crates/gamersequalizer-common/src/shm/header.rs`:**
   - Do `ShmHeader` a `init_defaults` přidat:
     - `pub game_dyn_mode: AtomicU32` (`0=Off, 1=Subtle, 2=Balanced, 3=Competitive`),
     - `pub game_dyn_stereo_width_pct: AtomicI32` (`0` = vypnuto),
     - `pub game_dyn_bass_mono_hz: AtomicU32` (`0` = vypnuto, např. `100` Hz),
     - `pub game_dyn_tune_version: AtomicU32`,
     - `pub game_dyn_tune: [AtomicI32; GAME_DYN_SLOTS]`.
3. **`crates/gamersequalizer-common/src/shm/mirror.rs`:**
   - Zkopírovat nová pole v `copy_controls_from` (hodnoty nejdřív, `game_dyn_tune_version` až po
     změně — identicky jako `duck_tune` na ř. 41–49).
   - Pokrýt testem v `crates/gamersequalizer-common/src/shm/tests.rs`.
4. **`crates/gamersequalizer-apo/src/stream.rs`:**
   - Přidat do `StreamProcessor` pole `dynamics: GameDynamics` (alokováno v `create`, žádné
     alokace v `process`) + `dyn_tune_version: u32` + `dyn_wet: f32` (crossfade).
   - Přidat testy do `crates/gamersequalizer-apo/src/tests.rs` (Game stream se zpracuje, Chat/Media
     stream je bitově nedotčený, bypass plynule vyfaduje).
5. **`crates/gamersequalizer-daemon/src/output_eq/settings.rs` & `publish.rs`:**
   - Do `OutputEqSettings` přidat `game_dynamics_mode` (enum s `#[serde(other)]` pro
     forward-kompatibilitu), `game_stereo_enhancer: bool`, `game_stereo_width_pct: i32` (default
     `10`), `game_bass_mono_hz: u32` (default `100`).
   - Publikovat do SHM v `OutputEq::apply`.
   - Volitelně načíst `%APPDATA%\GamersEqualizer\game_dyn_tuning.json` v daemonu (stejně jako
     `duck_tuning.json`), aby šlo dolaďovat parametry bez reinstalace APO.
6. **`crates/gamersequalizer-daemon/src/ui/tab_eq.rs` & `i18n_cs.rs`:**
   - Na kartu Game EQ přidat kompaktní kartu/sekci **Game dynamics** (*Off / Subtle / Balanced /
     Competitive*) + volitelný toggle **Stereo enhancer (Bass Mono + Width)**.
   - Pokud Stream APO neběží / není nainstalované, ukázat krátkou `Severity::Info` poznámku
     (stejný vzor jako na Chat/Media záložkách).

---

## Ověření a hranice rozsahu

- **Povinný gate před commitem každé fáze:** `scripts/check.ps1` (fmt, clippy na 0 varování vč.
  `debug-capture` a `cpu-stats`, workspace + vendor + installer testy).
- **Měření po Fázi D:** build s `-CpuStats` a kontrola `[Cpu]` logu Stream APO + poslechový test
  na hře společně s Discordem (ověřit, že Discord nepumpuje a Automatic ChatMix funguje normálně).
- **Vědomě mimo rozsah:** virtuální audio zařízení, multikanálová HRIR virtualizace, síťový kód,
  fallback dynamiky v `output.rs`.
