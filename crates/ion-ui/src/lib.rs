//! Ion's interactive client and conversation views.

pub mod app;
mod images;
pub use images::PromptImages;
mod models;
use ion_harness::{SessionTarget, routes::ModelQuery};
pub mod view;

use ion_tui::{
    Composer, Decoder, Frame, FrameScheduler, Key, Paint, Picker, PickerRow, Pointer, ShadowDiff,
    Span, Style, TermEvent, WriteStatus, display, list, screen,
};

pub use app::{
    Action, AgentChange, CredentialChange, Destination, EffortChoice, ExpectedOwner, ForkTarget,
    Intent, Mode, ModelCatalog, ModelFacts, ModelMeta, ModelOptions, ModelPricing, ModelSave,
    ModelSwitch, Navigation, ProviderAccess, ProviderInfo, Reload, SessionRows, SkillCommand,
    StatusOptions, Task, TerminalStart, ToolSetting, TreeSource, TreeTarget, TuiApp, TuiError,
    TuiHost, UiPrefs, run_terminal, run_terminal_with_host, run_terminal_with_mode,
};
#[cfg(windows)]
pub use app::{ConsoleInput, ConsoleOutput};
pub use view::{Anchor, Projector, ToolDisplay, Viewport};
