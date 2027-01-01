//! Installing the design into an egui context.
//!
//! Swiss/International: hairline rules, **square corners**, one red, and no
//! shadows. egui's defaults are none of those — its stock widget is a rounded,
//! raised button with a shadow — so every one of them is set here rather than
//! inherited. A token that is declared and not applied is a token that looks
//! applied and is not.
//!
//! **This replaced a 242-line translation layer.** Under GPUI the window
//! borrowed `Input` and `Scrollbar` from `gpui-component`, and a borrowed
//! component does not read [`Palette`] — it painted from that library's own
//! theme global. Left alone the window showed two design languages at once: a
//! rounded, blue-ringed, off-white text field inside a square, hairline-ruled,
//! one-red layout. Reconciling them meant assigning roughly forty `ThemeColor`
//! fields by name, in an order that two other library calls could silently
//! undo, against a dependency pinned exactly because a routine `cargo update`
//! could rename any of them. None of that survives the swap: egui has one
//! `Style`, we own all of it, and there is no second vocabulary to translate
//! into.
//!
//! The settings screen flips appearance by rebuilding the palette and calling
//! [`install`] again. That is cheap because the fonts are not part of it. They
//! do not depend on the palette, and handing egui font definitions it already
//! has is not free: it compares them byte for byte before deciding there is
//! nothing to rebuild, and with the system fallbacks that is some 40 MB of
//! font files on every flip. So the fonts go in once per context
//! ([`install_fonts`]), and the rest is assignments.

use crate::fonts;
use crate::tokens::{metrics, space, window, Palette};
use eframe::egui::{self, Context, CornerRadius, Stroke, TextStyle};

/// The design's faces, with the system's fallbacks behind them — once per
/// context; a second call does nothing. [`install`] calls it, so a window
/// that installs the theme has its fonts.
pub fn install_fonts(ctx: &Context) {
    let done = egui::Id::new("tgx_ui::theme::fonts installed");
    if ctx.data(|d| d.get_temp::<bool>(done)).unwrap_or(false) {
        return;
    }
    ctx.set_fonts(fonts::with_system_fallbacks());
    ctx.data_mut(|d| d.insert_temp(done, true));
}

/// Everything about the window that is a decision rather than a default.
///
/// Call once at startup, and again whenever the appearance changes.
pub fn install(ctx: &Context, palette: &Palette) {
    install_fonts(ctx);

    let mut style = (*ctx.style()).clone();

    // The design's scale, mapped onto the five roles egui lays text out with.
    // `Heading` is the medium weight rather than a larger size: this design
    // separates headings by face and tracking, not by scale.
    //
    // **`tokens::window`, not the stylesheet's scale**, which describes a web
    // page; these five roles are what a widget falls back to when a call site
    // does not name a font, and they have to be the same three sizes the call
    // sites use.
    style.text_styles = [
        (TextStyle::Body, fonts::sans(window::READING)),
        (TextStyle::Button, fonts::sans(window::READING)),
        (TextStyle::Small, fonts::sans(window::LABEL)),
        (TextStyle::Monospace, fonts::mono(window::LABEL)),
        (TextStyle::Heading, fonts::medium(window::READING)),
    ]
    .into();

    let v = &mut style.visuals;
    // **The library branches on this flag**, not on how light the colours it was
    // given happen to be. A dark palette under `dark_mode: false` gets a handful
    // of contrast decisions backwards while every colour looks right, which is
    // the hardest kind of mismatch to see. The same trap the GPUI version had,
    // one field instead of an enum.
    v.dark_mode = !palette.is_light();
    v.panel_fill = palette.bg;
    v.window_fill = palette.bg;
    v.faint_bg_color = palette.surface;
    v.extreme_bg_color = palette.surface;
    // Not `override_text_color`: that one colours an empty field's hint too, so
    // `YYYY-MM-DD` looked typed. Text that names no colour takes
    // `noninteractive`'s, below, and a hint takes this.
    v.weak_text_color = Some(palette.muted);
    v.hyperlink_color = palette.accent;
    v.selection.bg_fill = palette.accent.gamma_multiply(0.35);
    v.selection.stroke = Stroke::new(1.0_f32, palette.fg);

    // **Square, flat, hairline.** Each line below takes one default off.
    for w in [
        &mut v.widgets.noninteractive,
        &mut v.widgets.inactive,
        &mut v.widgets.hovered,
        &mut v.widgets.active,
        &mut v.widgets.open,
    ] {
        w.corner_radius = radius();
        w.bg_fill = palette.bg;
        w.weak_bg_fill = palette.bg;
        w.bg_stroke = Stroke::new(1.0_f32, palette.rule);
        w.fg_stroke = Stroke::new(1.0_f32, palette.fg);
        // egui grows a hovered widget by a couple of points by default. In a
        // layout ruled by hairlines that reads as the rule moving.
        w.expansion = 0.0;
    }
    v.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, palette.hairline);
    v.widgets.active.bg_stroke = Stroke::new(1.0_f32, palette.accent);
    v.widgets.active.bg_fill = palette.surface;
    v.widgets.active.weak_bg_fill = palette.surface;
    // **The design has no raised fill, so hover has to be the surface tint.**
    // Every control in this window is flat text or a hairline box; without one
    // state that differs, a framed widget — the sort menu is the only one —
    // gives no sign at all that the pointer is on it. `surface` is one step off
    // the page in both appearances, which is as far as this design goes.
    v.widgets.hovered.bg_fill = palette.surface;
    v.widgets.hovered.weak_bg_fill = palette.surface;
    v.widgets.open.bg_fill = palette.surface;
    v.widgets.open.weak_bg_fill = palette.surface;

    v.window_corner_radius = radius();
    v.menu_corner_radius = radius();
    v.window_stroke = Stroke::new(1.0_f32, palette.hairline);
    v.window_shadow = egui::epaint::Shadow::NONE;
    v.popup_shadow = egui::epaint::Shadow::NONE;

    // **The vertical component is small on purpose: it is paid on top of every
    // explicit gap.** `tokens::space` is a grid the panels lay themselves out
    // on, and egui adds `item_spacing.y` between every pair of widgets as well —
    // so at 8 a `BREAK` between two settings sections came out at 44 and change,
    // and the panel that was meant to read as five groups read as five islands
    // with a screenful of nothing between them. At 4 the grid is what shows.
    style.spacing.item_spacing = egui::vec2(space::TIGHT, 4.0);
    style.spacing.button_padding = egui::vec2(14.0, 7.0);
    style.spacing.interact_size.y = 30.0;

    // **A scroll bar takes its own room; it never lies over the content.**
    // egui's default is `floating`: the bar is drawn on top of whatever is at
    // the edge, so it covered the queue's × buttons and the catch-up strip's
    // chips, and grabbing it meant missing them or hitting them. `solid` gives
    // every scroll area a lane for its bar. The handle stays faintly visible at
    // rest, so a list that scrolls says so before it is hovered.
    style.spacing.scroll = egui::style::ScrollStyle {
        dormant_handle_opacity: 0.35,
        ..egui::style::ScrollStyle::solid()
    };

    // **Only content is selectable text, as on Windows.** egui makes every
    // label selectable by default: a text cursor over every heading, button
    // caption and count, a drag anywhere painting a selection across the
    // chrome, and a click on a row's words starting a selection instead of
    // clicking the row. Content turns it back on where it is drawn — a
    // summary, an answer, the export log, a message in the Viewer — with
    // `components::selectable`, and there a double-click selects a word and a
    // triple-click a paragraph.
    style.interaction.selectable_labels = false;

    // **Into both slots, and then the switch is pinned shut.**
    //
    // egui does not hold one style. It holds `light_style` and `dark_style` and
    // picks between them by `theme_preference`, which defaults to `System` —
    // and `Context::set_style`, the obvious call, writes only the slot in use.
    // So the design went into one slot, eframe reported the operating system's
    // appearance a few frames later, egui switched to the other, and the window
    // came up in **stock egui light**: near-white panels, rounded widgets, a
    // typeface nobody chose. Not a palette of ours at all, and nothing in this
    // crate had been asked to do it.
    //
    // Writing both slots makes the switch a no-op whichever way it goes; setting
    // the preference as well means `ctx.theme()` agrees with the palette, so
    // anything that branches on it — `dark_mode` is read by widgets that pick
    // their own contrast — gets the same answer the colours were chosen for.
    //
    // **This app's appearance is `settings.theme` and nothing else.** It is a
    // stored setting with a control in the nav bar; following the desktop as
    // well would be a second writer for one fact.
    let theme = if palette.is_light() {
        egui::Theme::Light
    } else {
        egui::Theme::Dark
    };
    let style: std::sync::Arc<egui::Style> = style.into();
    ctx.set_style_of(egui::Theme::Dark, style.clone());
    ctx.set_style_of(egui::Theme::Light, style);
    ctx.set_theme(theme);
}

/// `metrics::RADIUS` in the type egui wants.
///
/// It is `0.0` and says why: square corners are the design, not a default.
fn radius() -> CornerRadius {
    CornerRadius::same(metrics::RADIUS as u8)
}

/// The largest PNG-encoded image in an `.ico`, decoded for the window.
///
/// **eframe stamps its own logo on a window given no icon**, and the taskbar
/// draws the window's icon, not the exe's. `tools/make_icon.py` writes the
/// 256px size as PNG — the others are BMP — and eframe already links a PNG
/// decoder for its own logo, so reading the directory is all this adds.
/// `None` leaves eframe's default: a missing icon is cosmetic and never worth
/// failing a launch over. Both programs' windows wear theirs through this.
pub fn window_icon(ico: &[u8]) -> Option<egui::IconData> {
    let u16_at = |at: usize| Some(u16::from_le_bytes(ico.get(at..at + 2)?.try_into().ok()?));
    let u32_at = |at: usize| Some(u32::from_le_bytes(ico.get(at..at + 4)?.try_into().ok()?));
    let count = usize::from(u16_at(4)?);
    let png = (0..count)
        .filter_map(|i| {
            let entry = 6 + 16 * i;
            // A width byte of 0 means 256.
            let width = match *ico.get(entry)? {
                0 => 256,
                w => u32::from(w),
            };
            let size = u32_at(entry + 8)? as usize;
            let offset = u32_at(entry + 12)? as usize;
            let bytes = ico.get(offset..offset.checked_add(size)?)?;
            bytes.starts_with(b"\x89PNG").then_some((width, bytes))
        })
        .max_by_key(|(width, _)| *width)?
        .1;
    eframe::icon_data::from_png_bytes(png).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The style a fresh context ends up with under a palette.
    fn styled(palette: &Palette) -> egui::Style {
        let ctx = Context::default();
        install(&ctx, palette);
        (*ctx.style()).clone()
    }

    #[test]
    fn nothing_is_left_rounded() {
        // egui's stock widget is a rounded raised button, and a single missed
        // assignment is visible as one soft corner in a square layout.
        let style = styled(&Palette::dark());
        let v = &style.visuals;
        for w in [
            &v.widgets.noninteractive,
            &v.widgets.inactive,
            &v.widgets.hovered,
            &v.widgets.active,
            &v.widgets.open,
        ] {
            assert_eq!(w.corner_radius, CornerRadius::ZERO);
        }
        assert_eq!(v.window_corner_radius, CornerRadius::ZERO);
        assert_eq!(v.menu_corner_radius, CornerRadius::ZERO);
    }

    #[test]
    fn nothing_casts_a_shadow() {
        let v = styled(&Palette::light()).visuals;
        assert_eq!(v.window_shadow, egui::epaint::Shadow::NONE);
        assert_eq!(v.popup_shadow, egui::epaint::Shadow::NONE);
    }

    #[test]
    fn the_appearance_flag_follows_the_palette_not_the_default() {
        // Getting this backwards leaves every colour correct and a handful of
        // contrast decisions inverted.
        assert!(styled(&Palette::dark()).visuals.dark_mode);
        assert!(!styled(&Palette::light()).visuals.dark_mode);
    }

    #[test]
    fn the_page_is_the_palettes_page_in_both_appearances() {
        for palette in [Palette::light(), Palette::dark()] {
            let v = styled(&palette).visuals;
            assert_eq!(v.panel_fill, palette.bg);
            assert_eq!(v.window_fill, palette.bg);
            assert_eq!(v.text_color(), palette.fg);
            assert_eq!(v.weak_text_color(), palette.muted, "an empty field's hint");
            assert_eq!(v.override_text_color, None, "which an override would hide");
            assert_eq!(v.hyperlink_color, palette.accent);
        }
    }

    #[test]
    fn a_hovered_widget_does_not_grow() {
        // egui expands on hover by default. Under hairline rules that reads as
        // the rule itself moving, which is worse than no hover state at all.
        let v = styled(&Palette::dark()).visuals;
        assert_eq!(v.widgets.hovered.expansion, 0.0);
        assert_eq!(v.widgets.active.expansion, 0.0);
    }

    #[test]
    fn hover_is_visible_without_the_widget_moving() {
        // The two halves of the same rule. A flat design gives no depth cue, so
        // if the hovered fill equals the resting one there is no feedback at all
        // — and if the fix is expansion instead, the hairline beside it appears
        // to shift, which reads as a rendering fault.
        for palette in [Palette::light(), Palette::dark()] {
            let v = styled(&palette).visuals;
            assert_ne!(
                v.widgets.hovered.weak_bg_fill,
                v.widgets.inactive.weak_bg_fill
            );
            assert_eq!(v.widgets.hovered.expansion, v.widgets.inactive.expansion);
        }
    }

    #[test]
    fn the_desktops_appearance_cannot_replace_this_one() {
        // **The bug this whole function exists to survive.** egui holds a light
        // style and a dark style and chooses by `theme_preference`, which
        // defaults to `System`; `set_style` writes only the one in use. The
        // design went into one slot, eframe reported the operating system's
        // appearance a few frames later, and the window came up in stock egui
        // light — white panels, rounded widgets — with nothing in this crate
        // having asked for it.
        //
        // Both directions, because the trap is symmetric: a light palette on a
        // dark desktop fails exactly the same way.
        for palette in [Palette::dark(), Palette::light()] {
            let ctx = Context::default();
            install(&ctx, &palette);
            for switch in [
                egui::ThemePreference::Light,
                egui::ThemePreference::Dark,
                egui::ThemePreference::System,
            ] {
                ctx.set_theme(switch);
                assert_eq!(
                    ctx.style().visuals.panel_fill,
                    palette.bg,
                    "{switch:?} replaced the design"
                );
                assert_eq!(ctx.style().visuals.text_color(), palette.fg);
            }
        }
    }

    #[test]
    fn every_text_role_is_set_in_geist() {
        // `default_fonts` is off, so a role left pointing at a family we did not
        // register draws nothing at all rather than falling back.
        let style = styled(&Palette::dark());
        let fonts = fonts::definitions();
        for (role, id) in &style.text_styles {
            assert!(
                fonts.families.contains_key(&id.family),
                "{role:?} asks for {:?}, which is not registered",
                id.family
            );
        }
    }

    #[test]
    fn the_fonts_go_in_once_per_context() {
        // The probe: other definitions set after the first install are still
        // there after a second, which would have put ours back.
        let ctx = Context::default();
        let faces = |ctx: &Context| ctx.fonts(|f| f.definitions().font_data.len());
        install(&ctx, &Palette::dark());
        let _ = ctx.run(egui::RawInput::default(), |_| {});
        assert_eq!(faces(&ctx), fonts::with_system_fallbacks().font_data.len());

        ctx.set_fonts(fonts::definitions());
        install(&ctx, &Palette::light());
        let _ = ctx.run(egui::RawInput::default(), |_| {});
        assert_eq!(
            faces(&ctx),
            fonts::definitions().font_data.len(),
            "a change of appearance handed egui the fonts again"
        );
    }

    #[test]
    fn reinstalling_a_different_palette_replaces_the_first() {
        // The settings screen flips appearance by calling `install` again, so
        // nothing here may accumulate.
        let ctx = Context::default();
        install(&ctx, &Palette::dark());
        install(&ctx, &Palette::light());
        assert_eq!(ctx.style().visuals.panel_fill, Palette::light().bg);
        assert!(!ctx.style().visuals.dark_mode);
    }
}
