//! Ion's interactive client, conversation views and automation adapters.

pub mod app;
mod images;
pub use images::PromptImages;
mod models;
pub use models::ModelQuery;
pub mod proto;
pub mod view;

use ion_tui::{
    Composer, Decoder, Frame, FrameScheduler, Key, Paint, Picker, PickerRow, Pointer, ShadowDiff,
    Span, Style, TermEvent, WriteStatus, display, input, list, screen,
};

pub use app::{
    Action, ForkTarget, Intent, Mode, ModelCatalog, ModelFacts, ModelMeta, ModelOptions,
    ModelPricing, ModelRoute, ModelSwitch, ProviderAccess, ProviderInfo, Reload, SessionRows,
    SessionSwitch, SessionTarget, SkillCommand, StatusOptions, TerminalStart, ToolSetting,
    TreeSource, TreeTarget, TuiApp, TuiError, TuiHost, UNCONFIGURED_PROVIDER, UiPrefs,
    run_terminal, run_terminal_with_host, run_terminal_with_mode, unavailable_route,
};
#[cfg(windows)]
pub use app::{ConsoleInput, ConsoleOutput};
pub use view::{Anchor, Projector, ToolDisplay, Viewport};
