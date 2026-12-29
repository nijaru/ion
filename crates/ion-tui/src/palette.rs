use crate::{Color, Style, style::Surface};

type Rgb = [u8; 3];

/// Only request slots used by Ion. The caller sends these before its cursor
/// query so that missing replies never extend the startup deadline.
pub const QUERY: &[u8] = b"\x1b]10;?\x1b\\\x1b]11;?\x1b\\\x1b]4;1;?\x1b\\\x1b]4;2;?\x1b\\\x1b]4;3;?\x1b\\\x1b]4;4;?\x1b\\\x1b]4;5;?\x1b\\\x1b]4;6;?\x1b\\";

#[derive(Default)]
pub(crate) struct Reports {
    foreground: Option<Rgb>,
    background: Option<Rgb>,
    slots: [Option<Rgb>; 6],
}

impl Reports {
    // None is an ordinary Alt+], zero means a fragmented reply. Do not
    // consume an unrelated control key or the start of the next escape.
    pub fn consume(&mut self, body: &[u8]) -> Option<usize> {
        if ![b"10;".as_slice(), b"11;", b"4;"]
            .iter()
            .any(|p| body.starts_with(p) || p.starts_with(body))
        {
            return None;
        }
        for (i, &b) in body.iter().take(64).enumerate() {
            let end = match b {
                7 => i + 1,
                27 if body.len() == i + 1 => return Some(0),
                27 if body[i + 1] == b'\\' => i + 2,
                0..=31 | 127 => return Some(i),
                _ => continue,
            };
            self.record(&body[..i]);
            return Some(end);
        }
        Some(if body.len() >= 64 { 64 } else { 0 })
    }

    fn record(&mut self, body: &[u8]) -> Option<()> {
        let (slot, data) = std::str::from_utf8(body).ok()?.split_once(";rgb:")?;
        let mut parts = data.split('/');
        let mut rgb = [0; 3];
        for channel in &mut rgb {
            let s = parts.next()?;
            if !(1..=4).contains(&s.len()) || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
                return None;
            }
            let max = (1u32 << (4 * s.len())) - 1;
            *channel = ((u32::from_str_radix(s, 16).ok()? * 255 + max / 2) / max) as u8;
        }
        if parts.next().is_some() {
            return None;
        }
        let dest = match slot {
            "10" => &mut self.foreground,
            "11" => &mut self.background,
            "4;1" => &mut self.slots[0],
            "4;2" => &mut self.slots[1],
            "4;3" => &mut self.slots[2],
            "4;4" => &mut self.slots[3],
            "4;5" => &mut self.slots[4],
            "4;6" => &mut self.slots[5],
            _ => return None,
        };
        *dest = Some(rgb);
        Some(())
    }

    pub fn palette(&self) -> Option<Palette> {
        let bg = self.background?;
        let fg = self.foreground?;
        let muted = |target| {
            let end = if ratio(fg, bg) >= target { fg } else { ink(bg) };
            readable(bg, end, bg, target)
        };
        // Keep a readable terminal foreground verbatim. If it disappears
        // into the background, restore some headroom over quiet metadata.
        let body = (ratio(fg, bg) < 4.5).then(|| contrast_color(fg, bg, 7.0));
        let quiet = muted(4.5);
        let border = muted(2.0);
        let slots = self
            .slots
            .map(|slot| slot.map(|c| contrast_color(c, bg, 4.5)));
        let diff = [self.slots[0], self.slots[1]].map(|slot| {
            slot.map(|c| {
                let tint = mix(bg, c, 0.10);
                (contrast_color(c, tint, 4.5), color(tint))
            })
        });
        Some(Palette {
            body,
            quiet,
            border,
            slots,
            diff,
        })
    }
}

/// Resolved once per terminal, not per glyph or cached transcript row.
pub struct Palette {
    body: Option<Color>,
    quiet: Color,
    border: Color,
    slots: [Option<Color>; 6],
    diff: [Option<(Color, Color)>; 2],
}

impl Palette {
    pub(crate) fn resolve(&self, mut style: Style) -> Style {
        // Reverse video swaps the resolved pair, preserving its contrast.
        if style.bg.is_some() {
            return style;
        }
        if let Surface::Removal | Surface::Addition = style.surface
            && let Some((fg, bg)) = self.diff[usize::from(style.surface == Surface::Addition)]
        {
            style.fg = Some(fg);
            style.bg = Some(bg);
            return style;
        }
        let resolved = match style.fg {
            None if style.dim => {
                style.dim = false;
                Some(if style.surface == Surface::Rule {
                    self.border
                } else {
                    self.quiet
                })
            }
            None => self.body,
            Some(Color::DarkRed) => self.slots[0],
            Some(Color::DarkGreen) => self.slots[1],
            Some(Color::DarkYellow) => self.slots[2],
            Some(Color::DarkBlue) => self.slots[3],
            Some(Color::DarkMagenta) => self.slots[4],
            Some(Color::DarkCyan) => self.slots[5],
            _ => None,
        };
        if resolved.is_some() && style.fg.is_some() {
            // Semantic RGB slots are already contrast-adjusted for the terminal
            // background; emitting SGR 2 on top (e.g., code/links inside a
            // dim blockquote) would darken them below target contrast.
            style.dim = false;
        }
        style.fg = resolved.or(style.fg);
        style
    }
}

fn color([r, g, b]: Rgb) -> Color {
    Color::Rgb { r, g, b }
}
fn mix(a: Rgb, b: Rgb, t: f32) -> Rgb {
    std::array::from_fn(|i| (f32::from(a[i]) * (1.0 - t) + f32::from(b[i]) * t).round() as u8)
}
fn luminance(rgb: Rgb) -> f32 {
    let [r, g, b] = rgb.map(|v| {
        let n = f32::from(v) / 255.;
        if n <= 0.04045 {
            n / 12.92
        } else {
            ((n + 0.055) / 1.055).powf(2.4)
        }
    });
    0.2126 * r + 0.7152 * g + 0.0722 * b
}
fn ratio(a: Rgb, b: Rgb) -> f32 {
    let x = luminance(a) + 0.05;
    let y = luminance(b) + 0.05;
    x.max(y) / x.min(y)
}

fn ink(bg: Rgb) -> Rgb {
    if ratio([0; 3], bg) > ratio([255; 3], bg) {
        [0; 3]
    } else {
        [255; 3]
    }
}
fn contrast_color(c: Rgb, bg: Rgb, target: f32) -> Color {
    readable(c, ink(bg), bg, target)
}

// Keep an already readable hue. Otherwise find the smallest change toward
// a contrasting endpoint, checking the actual rounded sRGB samples.
fn readable(start: Rgb, end: Rgb, bg: Rgb, target: f32) -> Color {
    for step in 0..=100 {
        let c = mix(start, end, step as f32 / 100.);
        if ratio(c, bg) >= target {
            return color(c);
        }
    }
    color(end)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Decoder, Key, TermEvent, style::*};

    #[test]
    fn light_dark_and_low_contrast_roles_use_their_own_background() {
        let rgb = |c| match c {
            Color::Rgb { r, g, b } => [r, g, b],
            _ => panic!("expected truecolor"),
        };
        for (bg, fg) in [(255, 24), (16, 230), (119, 120), (96, 104), (0, 0)] {
            let base = [bg; 3];
            let p = Reports {
                background: Some(base),
                foreground: Some([fg; 3]),
                slots: [
                    Some([180, 40, 40]),
                    Some([60, 130, 50]),
                    Some(base),
                    Some([30, 70, 180]),
                    Some([170, 70, 150]),
                    Some([70, 155, 190]),
                ],
            }
            .palette()
            .unwrap();
            for style in [
                Style::default(),
                BOLD,
                ACCENT,
                LINK,
                CODE,
                PROMPT,
                ERR,
                OK,
                WARN,
                SELECT,
                DIM,
                THINK,
                ADD,
                REMOVE,
                BORDER,
                Style {
                    fg: CODE.fg,
                    ..THINK
                },
                Style {
                    fg: LINK.fg,
                    underline: true,
                    ..THINK
                },
            ] {
                let resolved = p.resolve(style);
                let surface = resolved.bg.map(rgb).unwrap_or(base);
                let text = resolved.fg.map(rgb).unwrap_or([fg; 3]);
                assert_eq!(resolved.bg.is_some(), matches!(style, ADD | REMOVE));
                assert!(!resolved.dim);
                assert!(ratio(text, surface) >= if style == BORDER { 2.0 } else { 4.5 });
                // A selection must invert the same readable pair, even on a tinted diff.
                assert_eq!(
                    p.resolve(Style {
                        reverse: true,
                        ..style
                    }),
                    Style {
                        reverse: true,
                        ..resolved
                    }
                );
            }
            let prompt = p.resolve(PROMPT);
            assert!(!prompt.bold);
            assert_eq!(prompt.bg, None);
            if ratio([fg; 3], base) >= 4.5 {
                assert_eq!(p.resolve(Style::default()), Style::default());
                assert_eq!(p.resolve(BOLD), BOLD);
            } else {
                let body = rgb(p.resolve(Style::default()).fg.unwrap());
                assert!(ratio(body, base) >= ratio(ink(base), base).min(7.0));
                assert!(ratio(body, base) > ratio(rgb(p.quiet), base));
            }
        }
    }

    #[test]
    fn isolated_alt_bracket_expires_even_while_probing_colors() {
        let mut d = Decoder::default();
        d.expect_colors();
        assert!(d.feed(b"\x1b]").is_empty());
        assert!(d.awaiting_escape());
        assert_eq!(d.expire_escape(), [TermEvent::Key(Key::AltChar(']'))]);
        assert!(!d.input_pending());
    }

    #[test]
    fn fragmented_and_late_reports_are_not_keystrokes_or_paste() {
        let mut d = Decoder::default();
        d.expect_colors();
        assert!(d.palette().is_none());
        let reports = "\x1b]10;rgb:ffff/fff/f\x07\x1b]11;rgb:00/0/0000\x1b\\";
        for byte in reports.bytes() {
            assert!(d.feed(&[byte]).is_empty());
            if byte == b';' {
                assert!(!d.awaiting_escape());
                assert!(d.expire_escape().is_empty());
            }
        }
        let p = d.palette().unwrap();
        assert_eq!(p.resolve(ACCENT), ACCENT);
        assert_eq!(p.resolve(CODE), CODE);
        assert_eq!(p.resolve(LINK), LINK);
        assert!(
            d.feed(b"\x1b]4;5;rgb:f/0/f\x07\x1b]4;4;rgb:8/a/f\x1b\\")
                .is_empty()
        );
        let p = d.palette().unwrap();
        assert_eq!(p.resolve(CODE).fg, Some(color([255, 0, 255])));
        assert_eq!(p.resolve(LINK).fg, Some(color([136, 170, 255])));
        assert!(p.resolve(LINK).underline);
        assert_eq!(p.resolve(WARN), WARN);
        assert!(d.feed(b"\x1b]4;6;rgb:00/").is_empty());
        assert!(d.expire_escape().is_empty());
        assert_eq!(d.feed(b"ffff/ffff\x07x"), [TermEvent::Key(Key::Char('x'))]);
        assert_eq!(
            d.palette().unwrap().resolve(ACCENT).fg,
            Some(color([0, 255, 255]))
        );
        assert_eq!(
            d.feed(format!("\x1b[200~{reports}\x1b[201~").as_bytes()),
            [TermEvent::Paste(reports.into())]
        );
        assert_eq!(d.feed(b"\x1b]11;rgb:bad\r"), [TermEvent::Key(Key::Enter)]);
    }
}
