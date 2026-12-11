//! Scoped to the main window so dialogs keep the system style.

use ripples_ipc::config::ServerTheme;

pub const WINDOW_NAME: &str = "ripples-themed-window";

pub struct Theme {
    provider: gtk::CssProvider,
    added: std::cell::Cell<bool>,
}

fn parse(c: &str) -> Option<(f64, f64, f64)> {
    let h = c.strip_prefix('#').filter(|h| h.len() == 6)?;
    let v = |i: usize| u8::from_str_radix(&h[i..i + 2], 16).ok().map(f64::from);
    Some((v(0)?, v(2)?, v(4)?))
}

fn mix(color: &str, target: &str, ratio: f64) -> Option<String> {
    let (a, b) = (parse(color)?, parse(target)?);
    let m = |x: f64, y: f64| (x * (1.0 - ratio) + y * ratio).round() as u8;
    Some(format!("#{:02x}{:02x}{:02x}", m(a.0, b.0), m(a.1, b.1), m(a.2, b.2)))
}

impl Theme {
    pub fn new() -> Self {
        Theme { provider: gtk::CssProvider::new(), added: Default::default() }
    }

    pub fn apply(&self, theme: Option<&ServerTheme>) {
        let Some(display) = gtk::gdk::Display::default() else { return };
        let Some(t) = theme else {
            if self.added.replace(false) {
                gtk::style_context_remove_provider_for_display(&display, &self.provider);
            }
            return;
        };
        let dark = adw::StyleManager::default().is_dark();
        let (card_bg, card_fg, ratio) = if dark { ("#171717", "#ebebeb", 0.85) } else { ("#ffffff", "#222222", 0.8) };
        let body = mix(&t.background, card_bg, ratio).unwrap_or_else(|| t.background.clone());
        self.provider.load_from_string(&format!(
            "#{WINDOW_NAME} {{ --window-bg-color: {body}; --window-fg-color: {card_fg}; \
             --headerbar-bg-color: {hb}; --headerbar-fg-color: {hbt}; --headerbar-backdrop-color: {hb}; \
             --accent-bg-color: {p}; --accent-fg-color: {pt}; --card-bg-color: {card_bg}; --card-fg-color: {card_fg}; }}",
            hb = t.background,
            hbt = t.background_text,
            p = t.primary,
            pt = t.primary_text,
        ));
        if !self.added.replace(true) {
            gtk::style_context_add_provider_for_display(&display, &self.provider, gtk::STYLE_PROVIDER_PRIORITY_USER);
        }
    }
}

impl Drop for Theme {
    fn drop(&mut self) {
        self.apply(None);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn mixes() {
        assert_eq!(super::mix("#000000", "#ffffff", 0.5).as_deref(), Some("#808080"));
        assert_eq!(super::mix("bad", "#ffffff", 0.5), None);
    }
}
