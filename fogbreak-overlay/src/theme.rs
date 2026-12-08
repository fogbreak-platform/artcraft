#![cfg(target_arch = "wasm32")]
#![forbid(unsafe_code)]
#![deny(
  clippy::unwrap_used,
  clippy::expect_used,
  clippy::panic,
  clippy::unimplemented,
  clippy::todo,
  clippy::unreachable
)]

use egui::{Color32, Context, FontFamily, FontId, Stroke, TextStyle, Visuals};
use fogbreak_craft_theme::{
  CARMEL_STONE_HEX, CARMEL_STONE_RGB, FOGBREAK_TEAL_RGB, FONT_FAMILY_MONO, FONT_FAMILY_SANS,
  MONTEREY_SHALE_HEX, MONTEREY_SHALE_RGB, clamp_font_size, palette,
};
use wasm_bindgen::JsCast as _;

const fn rgb(c: [u8; 3]) -> Color32 {
  Color32::from_rgb(c[0], c[1], c[2])
}

pub const MONTEREY_SHALE: Color32 = rgb(MONTEREY_SHALE_RGB);
pub const CARMEL_STONE: Color32 = rgb(CARMEL_STONE_RGB);
pub const FOGBREAK_TEAL: Color32 = rgb(FOGBREAK_TEAL_RGB);

pub fn initial_dark_mode() -> bool {
  let Some(window) = web_sys::window() else {
    return true;
  };
  if let Ok(search) = window.location().search() {
    if let Ok(params) = web_sys::UrlSearchParams::new_with_str(&search) {
      if let Some(theme) = params.get("theme") {
        return !theme.eq_ignore_ascii_case("light");
      }
    }
  }
  if let Some(doc) = window.document() {
    if let Some(root) = doc.document_element() {
      if let Some(attr) = root.get_attribute("data-theme") {
        return !attr.eq_ignore_ascii_case("light");
      }
    }
  }
  match window.match_media("(prefers-color-scheme: light)") {
    Ok(Some(mql)) => !mql.matches(),
    _ => true,
  }
}

pub fn sync_document_theme(dark: bool) {
  let Some(doc) = web_sys::window().and_then(|w| w.document()) else {
    return;
  };
  let mode = if dark { "dark" } else { "light" };
  let css_bg = if dark { MONTEREY_SHALE_HEX } else { CARMEL_STONE_HEX };
  if let Some(root) = doc.document_element() {
    let _ = root.set_attribute("data-theme", mode);
    if let Ok(el) = root.dyn_into::<web_sys::HtmlElement>() {
      let _ = el.style().set_property("background", css_bg);
    }
  }
  if let Some(body) = doc.body() {
    let _ = body.set_attribute("data-theme", mode);
    if let Ok(el) = body.dyn_into::<web_sys::HtmlElement>() {
      let _ = el.style().set_property("background", css_bg);
    }
  }
}

pub fn apply_palette(ctx: &Context, dark: bool) {
  artcraft_native::theme::apply_theme(ctx, dark);
  let p = palette(dark);
  let mut visuals = if dark { Visuals::dark() } else { Visuals::light() };
  let bg = rgb(p.background);
  let surface = rgb(p.surface);
  let text = rgb(p.text);
  let border = rgb(p.border);
  let accent = rgb(p.accent);

  visuals.dark_mode = p.dark;
  visuals.panel_fill = bg;
  visuals.window_fill = surface;
  visuals.faint_bg_color = bg;
  visuals.extreme_bg_color = bg;
  visuals.override_text_color = Some(text);
  visuals.warn_fg_color = rgb(p.warn);
  visuals.error_fg_color = rgb(p.bad);
  visuals.selection.bg_fill = accent;
  visuals.selection.stroke = Stroke::new(1.0, Color32::WHITE);
  visuals.hyperlink_color = accent;
  visuals.widgets.noninteractive.bg_fill = surface;
  visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, border);
  visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0, text);
  visuals.widgets.inactive.bg_fill = surface;
  visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, border);
  visuals.widgets.inactive.fg_stroke = Stroke::new(1.0, text);
  visuals.widgets.active.bg_fill = accent;
  visuals.widgets.active.fg_stroke = Stroke::new(1.0, Color32::WHITE);
  ctx.set_visuals(visuals);

  let _sans = FONT_FAMILY_SANS;
  let _mono = FONT_FAMILY_MONO;
  ctx.all_styles_mut(|style| {
    for (ts, font_id) in style.text_styles.iter_mut() {
      font_id.size = clamp_font_size(font_id.size);
      if *ts == TextStyle::Monospace {
        font_id.family = FontFamily::Monospace;
      }
    }
    style
      .text_styles
      .entry(TextStyle::Small)
      .or_insert_with(|| FontId::new(clamp_font_size(12.0), FontFamily::Proportional))
      .size = clamp_font_size(12.0);
  });

  sync_document_theme(dark);
}
