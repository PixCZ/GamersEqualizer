# Specifikace & handoff: SquigLink, síla herních presetů (UI + Flyout) a optimalizace EQ cesty

Implementační plán připravený k přímé implementaci na Windows. Respektuje architekturu a pravidla
GamersEqualizeru: **0.00 ms přidané latence, žádná virtuální zvukovka, žádný síťový kód, nulové
alokace v RT vlákně, přísná anti-cheat bezpečnost, 100% funkčnost pod Dolby Atmos / DTS:X a žádný
bump `shm_version!` (není nutná reinstalace APO)**.

---

## Proč tento rozsah (co bylo vědomě vypuštěno)

- **`AdaptiveFootstepEq` vypuštěno:** dynamické selektivní vytahování pásma kroků odporuje pravidlu
  anti-cheat bezpečnosti v `AGENTS.md` (žádné herně specifické detektory zvuků) a v praxi způsobuje
  šumové dýchání.
- **`StereoEnhancer` (Mid/Side Width + Bass Mono) vypuštěno:** na moderních noteboocích a PC s
  aktivním **Dolby Atmos / DTS:X** teče v `SFX` buď 7.1 stream (kde 2ch M/S neběží), nebo ticho
  (objektové audio `SFX` obchází); za Atmos/DTS nebo u her s vlastním HRTF (*CS2*, *Valorant*)
  navíc Mid/Side manipulace poškozuje fázová HRTF vodítka a zhoršuje předozadní lokalizaci.
- **`GameLeveller` v `SFX` odloženo:** hry s nativním objektovým prostorovým zvukem (*The Division
  2*, *Call of Duty*, *Battlefield*, *Overwatch 2*, *Cyberpunk 2077*…) `SFX` kompletně obcházejí
  (viz `win_audio/ducking/unheard.rs`), zatímco v `EFX` by nelineární komprese pumpovala i Discord.

To, co zůstává níže, má **0.00 ms latenci**, funguje u **100 % her včetně Dolby Atmos a DTS:X** i u
všech profilů naimportovaných z databáze **SteelSeries Sonar**, neovlivní Discord ani hudbu a
nevyžaduje změnu layoutu sdílené paměti.

---

## Přehled fází

| Fáze | Oblast                                                | Změna APO / SHM | Klíčové soubory                                                       |
| ---- | ----------------------------------------------------- | --------------- | --------------------------------------------------------------------- |
| A    | SquigLink kompatibilita v AutoEQ průvodci             | Ne              | `output_eq/autoeq.rs`, `ui/tab_headphones/autoeq_wizard.rs`           |
| B    | Síla herního presetu per-profil (okno + Tray Flyout)  | Ne              | `output_eq/`, `ui/tab_eq.rs`, `flyout.rs`, `flyout/paint.rs`, `daemon.rs` |
| C    | Výkonnostní a zero-click optimalizace EQ a UI cesty   | Bez SHM bumpu   | `output_eq/publish.rs`, `output_eq/auto_preamp.rs`, `common/src/biquad.rs`, `common/src/limiter.rs` |

Doporučené pořadí commitů: **A** → **B** → **C** (po každém kroku musí projít `scripts/check.ps1`).

---

## Fáze A — SquigLink kompatibilita (bez změny APO/SHM)

### Zjištění z průzkumu kódu
- `crates/gamersequalizer-daemon/src/output_eq/autoeq.rs`:
  - `parse_parametric_eq` (ř. 43) a `parse_filter_line` (ř. 252) **už podporují** formát SquigLinku
    (`Preamp: ...`, `Filter N: ON PK|LSC|HSC|LSQ|HSQ|LP|HP|NO Fc ... Hz Gain ... dB Q ...`, čárky i
    tečky).
  - **Chybí č. 1 — `scan_downloads` (ř. 178–205):** bere jen soubory s `name.contains("parametriceq")`.
    SquigLink exportuje soubory pojmenované typicky `filters.txt`, `<Model> Filters.txt` nebo
    `<Model> EQ.txt`, takže je průvodce ve `Downloads` nenajde.
  - **Chybí č. 2 — `review_file` (`autoeq_wizard.rs` ř. 420–423):** výchozí název profilu odřezává
    jen `" ParametricEQ"` a `" FixedBandEQ"`, ne `" Filters"` / `" EQ"`.
  - **Chybí č. 3 — `step_web_download` (`autoeq_wizard.rs` ř. 102–113):** nabízí tlačítko jen na
    `https://autoeq.app`.

### Konkrétní změny
1. **`output_eq/autoeq.rs`:**
   - V `scan_downloads` už se při čtení adresáře volá `entry.metadata()` (ř. 182) — vzít z ní rovnou
     i `metadata.len()`, aby nevznikl žádný další `stat` syscall.
   - Pro čerstvé `.txt` soubory (`len <= 65_536`), které neobsahují `parametriceq` / `graphiceq` /
     `fixedbandeq`, zkontrolovat obsah **nejvýše u 16 nejnovějších** kandidátů pomocí pevného stack
     bufferu `[u8; 2048]` (`File::read`, žádná heap alokace celého souboru): pokud začátek nezačíná
     `GraphicEQ:` a obsahuje alespoň jeden řádek parsovatelný přes `parse_filter_line`, zařadit do
     `scan.parametric_files`.
   - Přidat unit testy pro SquigLink export (`filters.txt` bez `Preamp:`, `LSC`/`HSC` bez `Q`,
     detekce v `scan_downloads` a limit počtu nahlížených souborů).
2. **`ui/tab_headphones/autoeq_wizard.rs`:**
   - V `step_web_download` přidat vedle `Open autoeq.app` druhé tlačítko na `https://squig.link`
     (otevírá se přes `shell::open_url`) se stručným návodem:
     *„Vyber sluchátka → Equalizer → AutoEQ → Export“*.
   - V `review_file` očistit i přípony `" Filters"`, `" filters"` a `" EQ"` (case-insensitive na
     konci názvu, pokud před nimi zůstane neprázdný název modelu).
   - V `step_web_find` upravit čekací text, aby zmiňoval i export ze SquigLinku (`filters.txt`).
3. **`i18n_cs.rs`:** doplnit překlady nových/upravených řetězců.

---

## Fáze B — Síla herního presetu per-profil v okně i Tray Flyoutu (bez změny APO/SHM)

### Klíčová návrhová rozhodnutí
1. **Per-profil uložení mimo samotný soubor profilu (`OutputEqSettings`):**
   - Presety ze SteelSeries Sonaru i herní mixy se výrazně liší hra od hry (*CS2 / Tarkov* mají
     ostré `+8` až `+10 dB` zdvihy, příběhové hry jemné `+3 dB`), takže síla presetu musí být
     zapamatovaná **pro každý herní profil zvlášť**.
   - Ukládáme ji do `OutputEqSettings` (`output_eq.json`) jako
     `pub game_intensity_by_profile: BTreeMap<String, f32>` (výchozí `1.0` = `100 %`; hodnota `1.0`
     se z mapy maže, aby JSON zůstal čistý), **nikoliv** do `profiles/game/<hra>.json`:
     - změna intenzity nevyvolává stav „neuložené změny v profilu“ (`out_eq_unsaved`),
     - soubory Sonar presetů na disku zůstávají bitově původní, takže `import_sonar` při budoucím
       reimportu ze Sonaru neododsune profil do `_deleted` a uživatel nepřijde o nastavené síly u
       jednotlivých her,
     - synchronizace mezi oknem a službou (`daemon`) už pro `output_eq.json` hotově funguje přes
       `ShmHeader::out_settings_version` (`OutputEq::tick` v `output_eq/detection.rs` ř. 87–96).
2. **Chování filtrů (včetně SteelSeries Sonar presetů):**
   - Rozsah: **`0.0 ..= 1.5` (`0 % ..= 150 %`)**.
   - Pro `intensity == 0.0`: vrátit prázdnou herní vrstvu (`Vec::new()`), aby `0 %` vyřadilo i
     případné `HighPass` / `LowPass` / `Notch` filtry v Sonar presetech a znamenalo skutečně `0 dB`
     rovnou čáru.
   - Pro `intensity > 0.0`: u pásem s `b.filter_type.uses_gain()` (`Peaking`, `LowShelf`,
     `HighShelf`) vynásobit `gain_db *= intensity` a zavolat `clamp_parameters()` (`±24 dB`);
     `HighPass` / `LowPass` / `Notch` ponechat beze změny; `profile.gain_db` (ruční trim hlasitosti
     profilu) neškálovat.
   - Škálování se provádí **pouze pro herní vrstvu** (jednou metodou `OutputEq::scaled_game_bands`),
     nikdy pro `Chat` / `Media` profily v `bus_result`. Protože `game_applied` v `OutputEq::apply`
     jde rovnou do `stream_eq` (`invert_bands`), inverze pro Discord a prohlížeč v `Stream APO` se
     přizpůsobí na setinu decibelu automaticky.
3. **Žádné `sync_all()` na disk během tažení myší:**
   - `write_atomic` volá `file.sync_all()`, což na NTFS trvá několik ms. Při tažení posuvníku (v
     egui okně i v Tray Flyoutu) se volá pouze `apply(shm)` v paměti; zápis `save_settings(shm)` se
     provede až při puštění myši (`drag_stopped()` v egui / `save == true` ve flyoutu) nebo při
     kliknutí na tlačítko.

### Konkrétní změny
1. **`output_eq/settings.rs`:**
   - Přidat `pub game_intensity_by_profile: BTreeMap<String, f32>` (`#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]`).
   - Přidat metody `pub fn game_intensity(&self, profile_name: &str) -> f32` (vrací hodnotu
     oříznutou na `0.0..=1.5`, default `1.0`) a
     `pub fn set_game_intensity(&mut self, profile_name: &str, value: f32)` (při
     `(v - 1.0).abs() < 0.005` klíč z mapy odebere, jinak uloží zaokrouhlené na setiny).
2. **`output_eq/publish.rs`:**
   - Přidat `pub fn scale_bands(bands: &[BiquadBand], intensity: f32) -> Vec<BiquadBand>`.
   - V `recompute` a `apply` použít naškálovaná pásma aktivního herního profilu (upravit
     `volume_change`, aby přijímal buď přímo pásma + `user_gain`, nebo oddělit herní vrstvu od
     `bus_layers` pro `Chat`/`Media`, aby `Chat` a `Media` zůstaly 100% nedotčené).
3. **Okno — `ui/tab_eq.rs`:**
   - Na kartě Game EQ (pod `volume_row` na ř. 97, když `game_profile().is_some()`) přidat řádek
     **Preset strength** (*Síla presetu*): posuvník `0 % ..= 150 %` + rychlá tlačítka
     `60 %` (*Gentle*), `100 %` (*Original*), `130 %` (*Strong*).
   - Během `changed()` volat `state.apply_output_eq()`, při puštění tažení / kliknutí na rychlé
     tlačítko volat `state.output_eq_do(|eq, shm| eq.save_settings(shm))`.
   - Pod grafem u legendy (ř. 118–125) zobrazit stručný popisek, pokud je síla presetu `!= 100 %`
     (např. *„Game profile at 65 % — dots show the unscaled preset“*).
4. **Tray Flyout — `flyout.rs`, `flyout/paint.rs`, `daemon.rs`:**
   - Do `MixChannel` (`flyout.rs` ř. 113) přidat variantu `GameEq`.
   - **Kdy se řádek zobrazí (`daemon.rs` `flyout_channels`):** pouze když `output_eq.settings.enabled`
     a `output_eq.game_profile().is_some()` (běží rozpoznaná hra s profilem nebo je zvolený fallback
     profil). Na ploše bez hry nepřidává do flyoutu nic.
   - **Rozsah a formát zadarmo přes existující `ChannelLevel`:** předat
     `ChannelLevel { volume: intensity, muted: !output_eq.settings.game_enabled, max: 1.5 }` —
     `channel_rows` i `paint.rs` (ř. 912) už nativně počítají s `max > 1.0` a automaticky vypíšou
     `0 %` .. `100 %` .. `150 %`.
   - **Vizuál (`flyout.rs` & `flyout/paint.rs`):**
     - Ikona `icons::EQUALIZER` (nebo `icons::SLIDERS` dle `ui/theme.rs`) v barvě `LAYER_COLOR` /
       `GAME_COLOR`.
     - Na pozici `100 %` (`x0 + (x1 - x0) * (1.0 / 1.5)`) vykreslit jemnou svislou rysku `100 %` na
       dráze slideru, aby šlo myší snadno trefit originál.
     - Název řádku (zobrazený v hover tooltipu): `Game EQ: <název aktivního profilu>`.
     - **Kliknutí na ikonu vlevo (`mutes() == true`):** přepíná `output_eq.settings.game_enabled` —
       hráč tak přímo ve hře dostane okamžité **A/B porovnání ušima** jedním klikem (při vypnutí
       zůstane řádek viditelný jako ztlumený, aby šel opět zapnout).
   - **Zpracování změny v `daemon.rs` (`Change::Channel { channel: MixChannel::GameEq, ... }`):**
     aktualizovat `output_eq.settings` (`set_game_intensity` + `game_enabled = !muted`), zavolat
     `output_eq.apply(header)` a při `save == true` zavolat `output_eq.save_settings(header)` (což
     atomicky uloží `output_eq.json` a zvedne `out_settings_version` pro případně otevřené okno).
5. **Testy & `i18n_cs.rs`:**
   - Unit testy: škálování na `0 %` (vypne i `HighPass`), `60 %`, `150 %` (clamp na `24 dB`), přesná
     inverze v `stream_eq`, `Chat`/`Media` profily neovlivněny, `MixChannel::GameEq` round-trip
     `0..1.5` ve `flyout.rs`.
   - České překlady v `i18n_cs.rs`.

---

## Fáze C — Výkonnostní a zero-latency optimalizace EQ cesty (bez bumpu `shm_version!`)

Samotná biquad smyčka v `crates/gamersequalizer-common/src/biquad.rs` už má **0.00 ms latenci**, SoA
stav v `f64` a runtime `FMA` vektorizaci (`sample_outer_lanes_fma::<CH>`). V navazujícím kódu jsou
ale čtyři konkrétní místa, kde ušetříme reálné CPU cykly v `audiodg.exe` i v UI a odstraníme drobné
lupnutí při změně počtu filtrů:

1. **Vyřazení `0 dB` („mrtvých“) filtrů před odesláním do APO (`output_eq/publish.rs` & `common/src/profile.rs`):**
   - Presety ze SteelSeries Sonaru mívají v databázi zapnutých všech 10 sekcí (`enabled: true`), i
     když část z nich má `gain_db == 0.0` (a totéž nastává u malých zisků při nízké intenzitě). Dnes
     se tyto jednotkové biquady počítají na každém vzorku v `OutputProcessor` a navíc se duplikují s
     `-0.0 dB` do každého `StreamProcessor` (Discord, prohlížeč) a zabírají sloty z limitu 32/64.
   - V `publish.rs` (`enabled_stages`) a v `invert_bands` (`profile.rs` ř. 164) vynechat pásma, kde
     `b.filter_type.uses_gain() && b.gain_db.abs() < 1e-4`. Funguje okamžitě i se stávajícím
     nainstalovaným APO.
2. **Zachování paměti předchozích sekcí v `BiquadCascade::set_bands` (`common/src/biquad.rs` ř. 55 & 256):**
   - Dnes při jakékoliv změně počtu sekcí (`self.coefs.len() != old_len` — např. při startu/ukončení
     hry nebo vypnutí `Game EQ` ve flyoutu) volá `FilterState::resize_and_zero` plošné `reset()` a
     vynuluje `z1`/`z2` i prvním sekcím **sluchátkové kalibrace (`hp`)**, což může na basovém
     shelfu jemně lupnout.
   - Upravit `FilterState::resize(len)` tak, aby pouze změnil délku (`z1.resize(len, 0.0)`,
     `z2.resize(len, 0.0)`): stávající sekce na začátku (`hp`) si udrží plynulý stav a pouze nově
     přidané sekce na konci začnou z nuly. Pokrýt unit testem v `biquad.rs`.
3. **Read-only fast-path v `PeakLimiter::process` (`common/src/limiter.rs` ř. 41–52):**
   - V `OutputProcessor` běží `PeakLimiter` na každém bloku. Po 99,9 % času je `self.gain == 1.0` a
     žádný vzorek v bloku nepřekračuje `LIMITER_KNEE` (`0.95`, `-0.45 dBFS`), ale dnešní kód přesto
     na každém vzorku násobí `* 1.0`, větví a zapisuje zpět do bufferu.
   - Přidat na začátek `PeakLimiter::process` rychlou kontrolu: pokud `self.gain >= 1.0 - 1e-6` a
     všechny vzorky v `buf` jsou konečné s `s.abs() <= LIMITER_KNEE`, okamžitě vrátit `return;`
     (čistý sekvenční read-only průchod, který LLVM automaticky vektorizuje přes AVX2/SSE2 bez
     jediného zápisu do paměti).
4. **Rychlý přepočet 512bodové křivky při tažení sliderů (`output_eq/auto_preamp.rs`):**
   - Kešovat logaritmickou mřížku 512 frekvencí v `OnceLock<[f32; FREQ_POINTS_COUNT]>` místo
     opakovaného volání `512× exp()` a alokací při každém snímku tažení posuvníku.
   - V `BiquadCoefficients::response_db_at` spočítat `cos_2w` a `sin_2w` přes goniometrické identity
     (`cos_2w = 2.0 * cos_w * cos_w - 1.0`, `sin_2w = 2.0 * sin_w * cos_w`) místo druhého volání
     transcendentních funkcí `(2.0 * w).cos()` a `(2.0 * w).sin()`.

---

## Ověření na Windows

- **Povinný gate po každé fázi:** `.\scripts\check.ps1` (fmt, clippy na 0 varování vč.
  `debug-capture` a `cpu-stats`, workspace + vendor + installer testy v PS 7 i Windows PS 5.1).
- **Živá zkouška:**
  1. AutoEQ průvodce → stáhnout `filters.txt` ze `squig.link`, ověřit automatické nalezení ve
     `Downloads` a čistý předvyplněný název profilu.
  2. Spustit hru se Sonar profilem + Discord → vyzkoušet posuvník síly presetu v okně i v Tray
     Flyoutu (včetně kliknutí na ikonu pro okamžitý A/B bypass `Game EQ`), zkontrolovat plynulost
     bez lupnutí a ověřit, že se po restartu hry načte uložená síla daného profilu.
