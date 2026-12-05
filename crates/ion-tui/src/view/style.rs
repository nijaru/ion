use crate::{Color, Style};

const BASE: Style = Style {
    fg: None,
    bg: None,
    bold: false,
    dim: false,
    italic: false,
    reverse: false,
};

pub(crate) const BOLD: Style = Style { bold: true, ..BASE };
pub(crate) const DIM: Style = Style { dim: true, ..BASE };
pub(crate) const THINK: Style = Style {
    italic: true,
    ..DIM
};
pub(crate) const ACCENT: Style = Style {
    fg: Some(Color::DarkCyan),
    ..BASE
};
pub(crate) const BRAND: Style = Style {
    bold: true,
    ..ACCENT
};
pub(crate) const OK: Style = Style {
    fg: Some(Color::DarkGreen),
    ..BASE
};
pub(crate) const ERR: Style = Style {
    fg: Some(Color::DarkRed),
    ..BASE
};
pub(crate) const WARN: Style = Style {
    fg: Some(Color::DarkYellow),
    ..BASE
};
pub(crate) const BORDER: Style = DIM;
pub(crate) const HEADING: Style = BRAND;
pub(crate) const LINK: Style = ACCENT;
pub(crate) const CODE: Style = WARN;
pub(crate) const SELECT: Style = Style {
    fg: Some(Color::Cyan),
    ..BOLD
};
