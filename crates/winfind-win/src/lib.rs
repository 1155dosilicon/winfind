//! Camada nativa Windows do `winfind`: janela Direct2D/DirectWrite + DWM,
//! hotkey/hook global, bandeja, instância única, execução des-elevada e cache de ícones.

pub mod actions;
pub mod error;
pub mod hotkey;
pub mod icons;
pub mod input;
pub mod instance;
pub mod render;
pub mod tray;
pub mod window;

pub use actions::{
    ActivationMode, copy_to_clipboard, execute_action, is_admin, run_deelevation_test,
};
pub use error::WinError;
pub use input::TextInput;
pub use instance::{SingleInstance, acquire_single_instance, init_process_dpi, to_wide};
pub use window::{AppCallbacks, StatusUpdate, UiHandle, run_event_loop};
