use super::*;
use std::cell::Cell;

#[derive(Clone, Copy)]
struct Palette {
    blue: Color,
    bg: Color,
    panel: Color,
    title: Color,
    text: Color,
    dim: Color,
    line: Color,
    sel: Color,
    green: Color,
    amber: Color,
    red: Color,
}

const DARK: Palette = Palette {
    blue: Color::from_rgb(97, 187, 255),
    bg: Color::from_rgb(19, 21, 25),
    panel: Color::from_rgb(35, 39, 46),
    title: Color::from_rgb(27, 30, 36),
    text: Color::from_rgb(226, 231, 239),
    dim: Color::from_rgb(154, 164, 178),
    line: Color::from_rgb(55, 60, 69),
    sel: Color::from_rgb(35, 74, 108),
    green: Color::from_rgb(93, 220, 181),
    amber: Color::from_rgb(255, 191, 105),
    red: Color::from_rgb(255, 132, 132),
};
const LIGHT: Palette = Palette {
    blue: Color::from_rgb(30, 112, 180),
    bg: Color::from_rgb(246, 248, 251),
    panel: Color::from_rgb(235, 239, 244),
    title: Color::from_rgb(255, 255, 255),
    text: Color::from_rgb(34, 40, 49),
    dim: Color::from_rgb(93, 105, 120),
    line: Color::from_rgb(208, 215, 224),
    sel: Color::from_rgb(210, 230, 248),
    green: Color::from_rgb(20, 132, 93),
    amber: Color::from_rgb(161, 102, 12),
    red: Color::from_rgb(190, 54, 60),
};
thread_local! { static LIGHT_MODE: Cell<bool> = const { Cell::new(false) }; }
fn palette() -> Palette {
    LIGHT_MODE.with(|v| if v.get() { LIGHT } else { DARK })
}
pub fn is_light() -> bool {
    LIGHT_MODE.with(Cell::get)
}
fn resolve_theme(light: bool, follow_system: bool, system: Option<egui::Theme>) -> bool {
    if follow_system {
        system.map_or(light, |theme| theme == egui::Theme::Light)
    } else {
        light
    }
}
pub fn desired_theme(ctx: &Context, light: bool, follow_system: bool) -> bool {
    resolve_theme(light, follow_system, ctx.system_theme())
}
pub fn refresh_theme(ctx: &Context, light: bool, follow_system: bool) {
    let light = desired_theme(ctx, light, follow_system);
    if is_light() != light || ctx.style().visuals.dark_mode != !light {
        apply(ctx, light);
    }
}
pub fn blue() -> Color {
    palette().blue
}
pub fn bg() -> Color {
    palette().bg
}
pub fn panel() -> Color {
    palette().panel
}
pub fn title() -> Color {
    palette().title
}
pub fn text() -> Color {
    palette().text
}
pub fn dim() -> Color {
    palette().dim
}
pub fn line() -> Color {
    palette().line
}
pub fn sel() -> Color {
    palette().sel
}
pub fn green() -> Color {
    palette().green
}
pub fn amber() -> Color {
    palette().amber
}
pub fn red() -> Color {
    palette().red
}

enum FontSource {
    Mapped(platform::FontView),
    Read(Vec<u8>),
}

fn system_font() -> Option<FontSource> {
    let fonts = PathBuf::from(std::env::var_os("WINDIR").unwrap_or_else(|| r"C:\Windows".into()))
        .join("Fonts");
    for name in [
        "msyh.ttc",
        "msyh.ttf",
        "NotoSansCJK-Regular.ttc",
        "simsun.ttc",
    ] {
        let path = fonts.join(name);
        if let Some(view) = platform::FontView::open(&path) {
            return Some(FontSource::Mapped(view));
        }
        if let Ok(bytes) = std::fs::read(path) {
            return Some(FontSource::Read(bytes));
        }
    }
    None
}

pub fn font_bytes() -> Option<&'static [u8]> {
    // epaint 会把动态字体复制进 FontVec。改用只读 FontRef，在 DPI 切换时共享一份字库。
    static CJK: std::sync::OnceLock<Option<FontSource>> = std::sync::OnceLock::new();
    match CJK.get_or_init(system_font).as_ref()? {
        FontSource::Mapped(view) => Some(view.bytes()),
        FontSource::Read(bytes) => Some(bytes),
    }
}

pub fn configure(ctx: &Context, light: bool) {
    if let Some(bytes) = font_bytes() {
        let mut f = egui::FontDefinitions::default();
        f.font_data.insert(
            "cjk".into(),
            std::sync::Arc::new(egui::FontData::from_static(bytes)),
        );
        for list in f.families.values_mut() {
            list.insert(0, "cjk".into());
        }
        ctx.set_fonts(f);
    }
    apply(ctx, light);
}

pub fn apply(ctx: &Context, light: bool) {
    LIGHT_MODE.with(|v| v.set(light));
    ctx.set_theme(if light {
        egui::Theme::Light
    } else {
        egui::Theme::Dark
    });
    let p = palette();
    ctx.style_mut(|s| {
        s.visuals = if light {
            egui::Visuals::light()
        } else {
            egui::Visuals::dark()
        };
        let v = &mut s.visuals;
        v.override_text_color = Some(p.text);
        v.weak_text_color = Some(p.dim);
        v.panel_fill = p.bg;
        v.window_fill = p.title;
        v.extreme_bg_color = p.bg;
        v.faint_bg_color = p.title;
        v.selection.bg_fill = p.sel;
        v.selection.stroke = Stroke::new(1_f32, p.blue);
        v.hyperlink_color = p.blue;
        v.window_corner_radius = 8.into();
        let w = &mut v.widgets;
        let hover = if light {
            Color::from_rgb(221, 235, 248)
        } else {
            Color::from_rgb(45, 63, 80)
        };
        for (z, fill, edge) in [
            (&mut w.inactive, p.panel, p.line),
            (&mut w.hovered, hover, p.blue),
            (&mut w.active, p.sel, p.blue),
            (&mut w.open, p.sel, p.blue),
            (&mut w.noninteractive, p.title, p.line),
        ] {
            z.bg_fill = fill;
            z.weak_bg_fill = fill;
            z.corner_radius = 5.into();
            z.bg_stroke = Stroke::new(1_f32, edge);
            z.fg_stroke = Stroke::new(1_f32, p.text);
            z.expansion = 0.;
        }
        s.spacing.item_spacing = egui::vec2(8., 6.);
        s.spacing.button_padding = egui::vec2(10., 4.);
        s.spacing.interact_size.y = 28.;
        for (t, f) in &mut s.text_styles {
            f.size = match t {
                egui::TextStyle::Small => 12.,
                egui::TextStyle::Heading => 18.,
                _ => 14.,
            };
        }
    });
}

pub fn icon() -> egui::IconData {
    egui::IconData {
        rgba: crate::icon::pixels(),
        width: 64,
        height: 64,
    }
}
pub fn logo(ui: &mut Ui) {
    let (r, _) = ui.allocate_exact_size(Vec2::splat(22.), egui::Sense::hover());
    ui.painter().rect_filled(r, 5., blue());
    for sign in [-1., 1.] {
        let c = r.center() - egui::vec2(0., 3.2 * sign);
        let point = |x: f32, y: f32| c + egui::vec2(x * sign, y * sign);
        ui.painter()
            .line_segment([point(-6.5, 0.), point(5., 0.)], Stroke::new(2_f32, bg()));
        ui.painter().add(egui::Shape::convex_polygon(
            vec![point(2., -3.5), point(7., 0.), point(2., 3.5)],
            bg(),
            Stroke::NONE,
        ));
    }
}
pub fn main_button(text: &str) -> Button<'_> {
    Button::new(RichText::new(text).color(bg()).strong())
        .fill(blue())
        .stroke(Stroke::NONE)
        .min_size(egui::vec2(96., 29.))
}
pub fn heading(ui: &mut Ui, value: &str) {
    ui.label(RichText::new(value).color(text()).size(16.).strong());
}
pub fn trim(ui: &mut Ui, value: &str, color: Color) {
    ui.add(Label::new(RichText::new(value).color(color)).truncate())
        .on_hover_text(value);
}
pub fn badge(ui: &mut Ui, value: &str, color: Color) {
    egui::Frame::new()
        .inner_margin(egui::Margin::symmetric(8, 3))
        .corner_radius(4)
        .fill(color.gamma_multiply(0.13))
        .show(ui, |ui| {
            ui.label(RichText::new(value).size(12.).color(color));
        });
}
impl App {
    #[cfg(feature = "validation")]
    pub(super) fn capture_frame(&mut self, ctx: &Context) {
        self.frame += 1;
        if self.frame == 6 {
            ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(Default::default()));
        }
        let image = ctx.input(|i| {
            i.events.iter().find_map(|e| {
                if let egui::Event::Screenshot { image, .. } = e {
                    Some(image.clone())
                } else {
                    None
                }
            })
        });
        if let Some(img) = image {
            let rgba: Vec<u8> = img.pixels.iter().flat_map(|p| p.to_array()).collect();
            let _ = image::save_buffer(
                self.capture.as_ref().unwrap(),
                &rgba,
                img.width() as u32,
                img.height() as u32,
                image::ColorType::Rgba8,
            );
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        if self.frame > 120 {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        ctx.request_repaint_after(Duration::from_millis(32));
    }
}

pub fn empty_art(ui: &mut Ui) {
    let (r, _) = ui.allocate_exact_size(egui::vec2(208., 66.), egui::Sense::hover());
    let p = ui.painter();
    let at = |x: f32, y: f32| r.min + egui::vec2(x, y);
    let box_at =
        |x: f32, y: f32, w: f32, h: f32| egui::Rect::from_min_size(at(x, y), egui::vec2(w, h));
    for x in [36., 172.] {
        p.circle_filled(at(x, 33.), 32., title());
    }
    let cyan = Color::from_rgb(46, 102, 124);
    p.rect_filled(box_at(14., 16., 20., 17.), 3., blue());
    p.rect_filled(box_at(14., 21., 46., 26.), 4., blue());
    p.rect_filled(box_at(18., 24., 37., 8.), 2., text());
    p.rect_filled(box_at(14., 28., 46., 22.), 3., sel());
    p.rect_stroke(
        box_at(14., 28., 46., 22.),
        3.,
        Stroke::new(1.3_f32, blue()),
        egui::StrokeKind::Inside,
    );
    for (offset, sign, color) in [(27., 1., blue()), (40., -1., green())] {
        let pt = |x: f32, y: f32| at(104. + x * sign, offset + y * sign);
        p.line_segment([pt(-24., 0.), pt(24., 0.)], Stroke::new(1.8_f32, color));
        p.add(egui::Shape::line(
            vec![pt(18., -5.), pt(24., 0.), pt(18., 5.)],
            Stroke::new(1.8_f32, color),
        ));
    }
    for (fill, n) in [(green(), 0.), (cyan, 1.5)] {
        p.circle_filled(at(161., 37.), 11. - n, fill);
        p.circle_filled(at(171., 30.), 15. - n, fill);
        p.circle_filled(at(184., 36.), 12. - n, fill);
        p.rect_filled(box_at(160., 31. + n, 24., 17. - 2. * n), 0., fill);
    }
    for x in [166., 172., 178.] {
        p.circle_filled(at(x, 37.), 1.8, green());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn theme_preference_system_fallback_and_live_palette() {
        assert!(!resolve_theme(false, false, Some(egui::Theme::Light)));
        assert!(resolve_theme(true, false, Some(egui::Theme::Dark)));
        assert!(resolve_theme(false, true, Some(egui::Theme::Light)));
        assert!(!resolve_theme(true, true, Some(egui::Theme::Dark)));
        assert!(resolve_theme(true, true, None));
        let ctx = Context::default();
        for (system, expected) in [(egui::Theme::Light, true), (egui::Theme::Dark, false)] {
            let input = egui::RawInput {
                system_theme: Some(system),
                ..Default::default()
            };
            let _ = ctx.run(input, |ctx| refresh_theme(ctx, false, true));
            assert_eq!(is_light(), expected);
            assert_eq!(ctx.style().visuals.dark_mode, !expected);
            assert_eq!(text(), if expected { LIGHT.text } else { DARK.text });
            assert_eq!(panel(), if expected { LIGHT.panel } else { DARK.panel });
        }
        apply(&ctx, false);
    }
}
