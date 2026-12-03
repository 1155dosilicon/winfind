//! Provedores de busca do `winfind`: apps, calculadora, ações do sistema e modo `Win+R`.

pub mod apps;
pub mod calc;
pub mod system;
pub mod winrun;

pub use apps::AppsProvider;
pub use calc::CalcProvider;
pub use system::SystemProvider;
pub use winrun::WinRunProvider;
