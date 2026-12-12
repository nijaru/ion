//! Input-first terminal UI over Ion's semantic transcript.

pub mod app;
pub mod composer;
mod display;
pub mod input;
mod list;
pub mod picker;
pub mod screen;
pub mod view;

#[cfg(any(unix, windows))]
pub use app::run_agent;
pub use app::{
    Action, ForkTarget, Intent, Mode, ModelMeta, ModelPricing, ModelRoute, ModelSwitch,
    SessionRows, SessionTarget, SkillCommand, StatusOptions, TerminalStart, TreeSource, TreeTarget,
    TuiApp, TuiError, TuiHost, UNCONFIGURED_PROVIDER, UiPrefs, run_terminal,
    run_terminal_with_host, run_terminal_with_mode, unavailable_route,
};
#[cfg(windows)]
pub use app::{ConsoleInput, ConsoleOutput};
pub use composer::Composer;
pub use input::{Decoder, FrameScheduler, Key, Paint, Pointer, TermEvent};
pub use picker::{Picker, PickerRow};
pub use screen::{Cell, Color, Frame, ShadowDiff, Span, Style, WriteStatus};
pub use view::{Anchor, Projector, ToolDisplay, Viewport};
