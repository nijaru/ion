//! Input-first terminal UI over Ion's semantic transcript.

pub mod app;
pub mod composer;
mod display;
pub mod input;
mod list;
mod models;
pub use models::ModelQuery;
pub mod picker;
pub mod screen;
pub mod view;

pub use app::{
    Action, ForkTarget, Intent, Mode, ModelCatalog, ModelFacts, ModelMeta, ModelPricing,
    ModelRoute, ModelSwitch, ProviderAccess, ProviderInfo, Reload, SessionRows, SessionSwitch,
    SessionTarget, SkillCommand, StatusOptions, TerminalStart, ToolSetting, TreeSource, TreeTarget,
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
