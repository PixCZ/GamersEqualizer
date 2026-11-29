//! The "add headphones" wizard: an AutoEQ / SquigLink profile into the app without going online.

use super::*;

const AUTOEQ_WEB_URL: &str = "https://autoeq.app";
const SQUIGLINK_WEB_URL: &str = "https://squig.link";

/// The wizard looks for the downloaded file this often (one directory listing).
const DOWNLOADS_RECHECK: Duration = Duration::from_secs(2);
/// A ParametricEQ.txt is about 1 kB; a picked file far larger is not one and is not read.
const MAX_EQ_FILE_BYTES: u64 = 1024 * 1024;

/// Which website's step-by-step guide is shown in `Step::Import`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum GuideSite {
  #[default]
  AutoEq,
  SquigLink,
}

/// Steps of the "add headphones" wizard.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum Step {
  /// Download from autoeq.app / squig.link (watched live in Downloads), pick a file, or paste.
  #[default]
  Import,
  /// Check the file, name it, save.
  Review,
  Done,
}

/// A file (or pasted text) waiting for the user's OK.
#[derive(Debug, Clone)]
pub(super) struct Candidate {
  name: String,
  /// Where it came from, shown to the user.
  origin: String,
  parsed: Option<ParsedEq>,
  checks: Vec<Check>,
}

pub(super) fn wizard(ui: &mut Ui, state: &mut AppState, device_name: &str) {
  let step = state.headphones_ui.step;
  ui.horizontal(|ui| {
    theme::card_title(ui, Some((icons::HEADPHONES, COLOR)), tr("Add headphones from AutoEQ"));
    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
      if ui.button(theme::with_icon(icons::CLOSE, tr("Close"))).clicked() {
        state.headphones_ui.wizard_open = Some(false);
      }
    });
  });
  ui.label(theme::caption(tr(
    "AutoEQ is a free database of measured corrections for thousands of headphones. GamersEqualizer never connects to the internet — download the file in your browser, and the app will locate and verify it.",
  )));
  ui.add_space(8.0);
  match step {
    Step::Import => step_import(ui, state),
    Step::Review => step_review(ui, state, device_name),
    Step::Done => step_done(ui, state, device_name),
  }
}

fn step_import(ui: &mut Ui, state: &mut AppState) {
  refresh_downloads(ui, state);

  ui.horizontal_wrapped(|ui| {
    ui.label(tr("Where to download:"));
    ui.selectable_value(&mut state.headphones_ui.guide_site, GuideSite::AutoEq, tr("autoeq.app (easiest)"));
    ui.selectable_value(&mut state.headphones_ui.guide_site, GuideSite::SquigLink, tr("squig.link (more models)"));
  });
  ui.add_space(4.0);

  match state.headphones_ui.guide_site {
    GuideSite::AutoEq => {
      numbered(ui, 1, tr("Open autoeq.app, type your headphone model at the top and pick it from the list."));
      if ui.button(theme::with_icon(icons::GLOBE, tr("Open autoeq.app"))).on_hover_text(AUTOEQ_WEB_URL).clicked() {
        shell::open_url(AUTOEQ_WEB_URL);
      }
      numbered(
        ui,
        2,
        tr("In \"Select equalizer app\" choose \"EqualizerAPO ParametricEq\" (not GraphicEq) and click Download."),
      );
      numbered(ui, 3, tr("Pick the downloaded file below — it appears automatically once saved."));
    }
    GuideSite::SquigLink => {
      numbered(ui, 1, tr("Open squig.link, search for your headphones and click them so they appear on the graph."));
      if ui.button(theme::with_icon(icons::GLOBE, tr("Open squig.link"))).on_hover_text(SQUIGLINK_WEB_URL).clicked() {
        shell::open_url(SQUIGLINK_WEB_URL);
      }
      numbered(ui, 2, tr("Switch to the \"Equalizer\" tab, pick your model and target curve, then click \"AutoEQ\"."));
      numbered(
        ui,
        3,
        tr("Scroll below the filter list and click \"Export\" (not \"Export Graphic EQ\"). The file appears below."),
      );
    }
  }

  ui.add_space(8.0);
  let dir = autoeq::downloads_dir().map(|d| d.display().to_string()).unwrap_or_else(|| tr("Downloads").into());
  let scan = state.headphones_ui.downloads.clone();
  theme::inset_frame(ui).show(ui, |ui| {
    ui.set_width(ui.available_width());
    if scan.parametric_files.is_empty() {
      theme::status_line(
        ui,
        Severity::Info,
        &trf("No AutoEQ file in {} yet — downloaded files appear here automatically.", &[&dir]),
      );
    } else {
      theme::status_line(ui, Severity::Success, tr("Found in Downloads (newest first):"));
      for path in scan.parametric_files.iter().take(5) {
        ui.horizontal(|ui| {
          if ui.button(tr("Use this")).clicked() {
            review_file(state, path);
          }
          ui.label(path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default());
        });
      }
    }
    if let Some(wrong) = scan.other_variants.first() {
      let name = wrong.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
      theme::status_line(
        ui,
        Severity::Warning,
        &trf("\"{}\" is a different variant. On autoeq.app choose a Parametric EQ app and download again.", &[&name]),
      );
    }
  });

  ui.add_space(8.0);
  if ui.button(theme::with_icon(icons::OPEN, tr("Pick a file myself..."))).clicked()
    && let Some(path) = shell::pick_text_file(tr("AutoEQ / Equalizer APO parametric EQ"))
  {
    review_file(state, &path);
  }
  ui.add_space(4.0);
  egui::CollapsingHeader::new(tr("Paste EQ text instead")).show(ui, |ui| paste_box(ui, state));
}

fn step_review(ui: &mut Ui, state: &mut AppState, device_name: &str) {
  ui.label(theme::strong(tr("Check before saving"), 14.0));
  let Some(mut candidate) = state.headphones_ui.candidate.clone() else {
    go(state, Step::Import);
    return;
  };
  ui.label(theme::caption(trf("From: {}", &[&candidate.origin])));
  for check in &candidate.checks {
    let severity = match check.level {
      CheckLevel::Ok => Severity::Success,
      CheckLevel::Warning => Severity::Warning,
      CheckLevel::Error => Severity::Error,
    };
    theme::status_line(ui, severity, &check.text);
  }
  let usable = candidate.parsed.is_some() && candidate.checks.iter().all(|c| c.level != CheckLevel::Error);
  if let Some(parsed) = candidate.parsed.as_ref() {
    response_plot(ui, "hp_review_plot", &parsed.bands, COLOR, 120.0);
  }
  ui.horizontal(|ui| {
    ui.label(tr("Name:"));
    ui.add(egui::TextEdit::singleline(&mut candidate.name).desired_width(280.0));
  });
  let exists = state.output_eq.layer_profile_exists(OutputLayer::Headphone, &candidate.name);
  if exists {
    theme::status_line(ui, Severity::Warning, tr("A profile with this name exists and will be replaced."));
  }
  let mut save = false;
  ui.horizontal(|ui| {
    if ui.button(theme::with_icon(icons::BACK, tr("Back"))).clicked() {
      go(state, Step::Import);
    }
    let label = trf("💾  Save and use on {}", &[&crate::ui::truncate_chars(device_name, 28)]);
    save = ui.add_enabled(usable && !candidate.name.trim().is_empty(), theme::accent_button(ui, &label)).clicked();
  });
  if save && let Some(parsed) = candidate.parsed.clone() {
    let name = candidate.name.trim().to_string();
    let mut profile = ParametricProfile::new(name.clone(), VadType::Media);
    profile.bands = parsed.bands;
    profile.preamp_db = parsed.preamp_db;
    profile.is_custom = false;
    profile.remember_original();
    match state.output_eq_do(|eq, shm| eq.add_layer_profile(OutputLayer::Headphone, profile, shm)) {
      Ok(()) => {
        state.headphones_ui.saved_name = Some(name);
        go(state, Step::Done);
        return;
      }
      // Stays on this step with the reason; a warning, so another name can be tried.
      Err(e) => {
        log::warn!("[OutputEq] could not add headphone profile {name}: {e}");
        let text = trf("Could not save \"{}\": {}", &[&name, &e]);
        candidate.checks.retain(|c| c.text != text);
        candidate.checks.push(Check { level: CheckLevel::Warning, text });
      }
    }
  }
  state.headphones_ui.candidate = Some(candidate);
}

fn step_done(ui: &mut Ui, state: &mut AppState, device_name: &str) {
  let name = state.headphones_ui.saved_name.clone().unwrap_or_default();
  theme::status_line(ui, Severity::Success, &trf("\"{}\" is now used on {}.", &[&name, &device_name]));
  ui.label(tr("Try it: play music you know well and switch \"Headphone EQ\" above off and on to compare."));
  let installed = state.headphones_ui.apo.as_ref().is_some_and(|(c, _)| c.status == ApoStatus::Active);
  if !installed {
    theme::status_line(
      ui,
      Severity::Warning,
      tr(
        "You won't hear a difference until the output EQ is installed on this device (button at the top of this tab).",
      ),
    );
  }
  ui.horizontal(|ui| {
    if ui.button(theme::with_icon(icons::ADD, tr("Add another pair"))).clicked() {
      go(state, Step::Import);
    }
    if ui.button(tr("Close")).clicked() {
      state.headphones_ui.wizard_open = Some(false);
    }
  });
}

// --- wizard helpers --------------------------------------------------------------------------

fn go(state: &mut AppState, step: Step) {
  state.headphones_ui.step = step;
  state.headphones_ui.downloads_checked = None;
}

fn numbered(ui: &mut Ui, n: u32, text: &str) {
  ui.horizontal_wrapped(|ui| {
    let p = theme::palette(ui);
    // Numbered circle, like the steps in Windows setup pages.
    let (rect, _) = ui.allocate_exact_size(egui::vec2(22.0, 22.0), egui::Sense::hover());
    ui.painter().circle_filled(rect.center(), 11.0, p.accent_fill);
    ui.painter().text(
      rect.center(),
      egui::Align2::CENTER_CENTER,
      n.to_string(),
      egui::FontId::proportional(12.0),
      p.on_accent,
    );
    ui.label(text);
  });
}

fn paste_box(ui: &mut Ui, state: &mut AppState) {
  ui.add(
    egui::TextEdit::multiline(&mut state.headphones_ui.paste_text)
      .desired_rows(3)
      .desired_width(f32::INFINITY)
      .font(egui::TextStyle::Monospace)
      .hint_text("Preamp: -6.4 dB\nFilter 1: ON LSC Fc 105 Hz Gain 6.7 dB Q 0.70\n..."),
  );
  ui.horizontal(|ui| {
    ui.add(
      egui::TextEdit::singleline(&mut state.headphones_ui.paste_name)
        .hint_text(tr("headphone name"))
        .desired_width(200.0),
    );
    let can = !state.headphones_ui.paste_text.trim().is_empty();
    if ui.add_enabled(can, egui::Button::new(tr("Check pasted text"))).clicked() {
      let text = state.headphones_ui.paste_text.clone();
      let name = state.headphones_ui.paste_name.trim().to_string();
      let name = if name.is_empty() { tr("My headphones").to_string() } else { name };
      review_text(state, &text, &name, tr("pasted text"), "");
    }
  });
}

fn refresh_downloads(ui: &mut Ui, state: &mut AppState) {
  let ui_state = &mut state.headphones_ui;
  if ui_state.downloads_checked.is_none_or(|t| t.elapsed() >= DOWNLOADS_RECHECK) {
    ui_state.downloads_checked = Some(Instant::now());
    ui_state.downloads = autoeq::downloads_dir().map(|d| autoeq::scan_downloads(&d)).unwrap_or_default();
  }
  ui.ctx().request_repaint_after(DOWNLOADS_RECHECK);
}

fn review_file(state: &mut AppState, path: &Path) {
  let file_name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
  let default_name = default_profile_name(&file_name);
  let too_big = std::fs::metadata(path).map(|m| m.len()).ok().filter(|&len| len > MAX_EQ_FILE_BYTES);
  let read = match too_big {
    Some(len) => {
      Err(trf("{} kB is too large for an EQ file — make sure you picked a ParametricEQ.txt file.", &[&(len / 1024)]))
    }
    None => std::fs::read_to_string(path).map_err(|e| e.to_string()),
  };
  match read {
    Ok(text) => review_text(state, &text, &default_name, &path.display().to_string(), &file_name),
    Err(e) => {
      let checks = vec![Check { level: CheckLevel::Error, text: trf("Could not read the file: {}", &[&e]) }];
      state.headphones_ui.candidate =
        Some(Candidate { name: default_name, origin: path.display().to_string(), parsed: None, checks });
      go(state, Step::Review);
    }
  }
}

fn review_text(state: &mut AppState, text: &str, name: &str, origin: &str, file_name: &str) {
  let (parsed, checks) = autoeq::check_file(text, file_name);
  state.headphones_ui.candidate =
    Some(Candidate { name: name.to_string(), origin: origin.to_string(), parsed, checks });
  go(state, Step::Review);
}

/// Strips `.txt` and AutoEQ / SquigLink filename suffixes when a non-empty model name remains.
fn default_profile_name(file_name: &str) -> String {
  let stem = strip_suffix_ci(file_name, ".txt").unwrap_or(file_name);
  for suffix in [" ParametricEQ", " FixedBandEQ", " Filters", " EQ"] {
    if let Some(prefix) = strip_suffix_ci(stem, suffix)
      && !prefix.trim().is_empty()
    {
      return prefix.trim().to_string();
    }
  }
  stem.trim().to_string()
}

fn strip_suffix_ci<'a>(s: &'a str, suffix: &str) -> Option<&'a str> {
  let idx = s.len().checked_sub(suffix.len())?;
  if !s.is_char_boundary(idx) {
    return None;
  }
  s.get(idx..)?.eq_ignore_ascii_case(suffix).then(|| s.get(..idx))?
}

#[cfg(test)]
mod tests {
  use super::default_profile_name;

  #[test]
  fn cleans_autoeq_and_squiglink_file_names() {
    assert_eq!(default_profile_name("Sennheiser HD 600 ParametricEQ.txt"), "Sennheiser HD 600");
    assert_eq!(default_profile_name("Sennheiser HD 600 FixedBandEQ.txt"), "Sennheiser HD 600");
    assert_eq!(default_profile_name("Moondrop Chu 2 Filters.txt"), "Moondrop Chu 2");
    assert_eq!(default_profile_name("Moondrop Chu 2 filters.txt"), "Moondrop Chu 2");
    assert_eq!(default_profile_name("Moondrop Chu 2 EQ.TXT"), "Moondrop Chu 2");
    assert_eq!(default_profile_name("filters.txt"), "filters");
    assert_eq!(default_profile_name(" EQ.txt"), "EQ");
  }
}
