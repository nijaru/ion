use crate::{Color, Style};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Surface {
    #[default]
    Plain,
    Rule,
    Prompt,
    Addition,
    Removal,
}

const BASE: Style = Style {
    surface: Surface::Plain,
    fg: None,
    bg: None,
    bold: false,
    dim: false,
    italic: false,
    underline: false,
    strike: false,
    reverse: false,
};

pub const BOLD: Style = Style { bold: true, ..BASE };
pub const DIM: Style = Style { dim: true, ..BASE };
pub const THINK: Style = Style {
    italic: true,
    ..DIM
};
pub const ACCENT: Style = Style {
    fg: Some(Color::DarkCyan),
    ..BASE
};
pub const BRAND: Style = Style {
    bold: true,
    ..ACCENT
};
// Bold accent is the fallback when the terminal doesn't report its colors.
pub const PROMPT: Style = Style {
    surface: Surface::Prompt,
    ..BRAND
};
pub const OK: Style = Style {
    fg: Some(Color::DarkGreen),
    ..BASE
};
pub const ERR: Style = Style {
    fg: Some(Color::DarkRed),
    ..BASE
};
pub const WARN: Style = Style {
    fg: Some(Color::DarkYellow),
    ..BASE
};
pub const BORDER: Style = Style {
    surface: Surface::Rule,
    ..DIM
};
pub const ADD: Style = Style {
    surface: Surface::Addition,
    ..OK
};
pub const REMOVE: Style = Style {
    surface: Surface::Removal,
    ..ERR
};
pub const LINK: Style = Style {
    underline: true,
    fg: Some(Color::DarkBlue),
    ..BASE
};
pub const CODE: Style = Style {
    fg: Some(Color::DarkMagenta),
    ..BASE
};
pub const SELECT: Style = BRAND;
