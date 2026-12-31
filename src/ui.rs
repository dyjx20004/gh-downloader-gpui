use gpui::{Div, ElementId, FontWeight, Global, Stateful, div, prelude::*, px, rgb, rgba};

#[derive(Clone, Copy)]
pub struct Theme {
    pub canvas: u32,
    pub surface: u32,
    pub raised: u32,
    pub line: u32,
    pub ink: u32,
    pub sub: u32,
    pub muted: u32,
    pub link: u32,
    pub selected: u32,
    pub primary: u32,
    pub positive: u32,
    pub warning: u32,
    pub negative: u32,
}
impl Global for Theme {}
pub const DARK: Theme = Theme {
    canvas: 0x101115,
    surface: 0x1b1d23,
    raised: 0x22242b,
    line: 0xffffff14,
    ink: 0xf4f6fb,
    sub: 0xacb3c0,
    muted: 0x9aa3b3,
    link: 0x82b2ff,
    selected: 0x202f4b,
    primary: 0x2363de,
    positive: 0x51d5a6,
    warning: 0xffcb67,
    negative: 0xff858c,
};
pub const LIGHT: Theme = Theme {
    canvas: 0xf4f6f9,
    surface: 0xffffff,
    raised: 0xffffff,
    line: 0x182d531a,
    ink: 0x181c25,
    sub: 0x525c6d,
    muted: 0x606a7a,
    link: 0x185acc,
    selected: 0xe4eeff,
    primary: 0x205cd8,
    positive: 0x087550,
    warning: 0x915900,
    negative: 0xbf2c42,
};

pub fn row(gap: f32) -> Div {
    div().flex().items_center().gap(px(gap))
}
pub fn icon(glyph: &'static str) -> Div {
    div()
        .font_family("Segoe Fluent Icons")
        .font_weight(FontWeight::NORMAL)
        .text_size(px(18.))
        .line_height(px(20.))
        .w(px(18.))
        .flex_shrink_0()
        .child(glyph)
}
pub fn heading(title: &'static str) -> Div {
    div()
        .text_size(px(20.))
        .line_height(px(28.))
        .font_weight(FontWeight::SEMIBOLD)
        .child(title)
}
pub fn meta(compact: bool) -> Div {
    div()
        .text_size(px(if compact { 12. } else { 13. }))
        .line_height(px(if compact { 18. } else { 20. }))
}
impl Theme {
    pub fn dark(self) -> bool {
        self.canvas == DARK.canvas
    }
    pub fn panel(self) -> Div {
        div()
            .flex()
            .flex_col()
            .flex_shrink_0()
            .gap(px(16.))
            .p(px(24.))
            .bg(rgb(self.surface))
            .rounded(px(18.))
            .border_1()
            .border_color(rgba(self.line))
    }
    pub fn button(self, id: impl Into<ElementId>, label: &'static str) -> Stateful<Div> {
        row(8.)
            .id(id)
            .tab_index(0)
            .justify_center()
            .flex_shrink_0()
            .h(px(40.))
            .px(px(14.))
            .rounded(px(10.))
            .border_1()
            .border_color(rgba(self.line))
            .bg(rgb(self.raised))
            .text_color(rgb(self.ink))
            .text_size(px(14.))
            .line_height(px(20.))
            .font_weight(FontWeight::SEMIBOLD)
            .cursor_pointer()
            .hover(|s| s.bg(rgb(self.selected)).border_color(rgb(self.link)))
            .active(|s| s.bg(rgb(self.selected)))
            .focus_visible(|s| s.border_color(rgb(self.link)))
            .when(!label.is_empty(), |b| b.child(label))
    }
    pub fn link_button(self, id: impl Into<ElementId>, label: &'static str) -> Stateful<Div> {
        self.button(id, label)
            .h(px(32.))
            .px(px(10.))
            .bg(rgba(0))
            .border_color(rgba(0))
            .text_color(rgb(self.link))
    }
}

struct FullText(String);
impl Render for FullText {
    fn render(&mut self, _: &mut gpui::Window, cx: &mut gpui::Context<Self>) -> impl IntoElement {
        let t = *cx.global::<Theme>();
        div()
            .max_w(px(500.))
            .p(px(12.))
            .rounded(px(10.))
            .bg(rgb(t.raised))
            .border_1()
            .border_color(rgba(t.line))
            .shadow_md()
            .text_size(px(14.))
            .line_height(px(20.))
            .text_color(rgb(t.ink))
            .child(self.0.clone())
    }
}

pub fn full_text(text: String) -> impl Fn(&mut gpui::Window, &mut gpui::App) -> gpui::AnyView {
    move |_, cx| cx.new(|_| FullText(text.clone())).into()
}
