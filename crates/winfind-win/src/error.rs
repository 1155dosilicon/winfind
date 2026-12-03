//! Erros da camada Windows (`winfind-win`).

use thiserror::Error;

#[derive(Debug, Error)]
pub enum WinError {
    #[error("falha na API do Windows ({api}): código {code}")]
    Win32 { api: &'static str, code: u32 },
    #[error("falha COM/Direct2D ({context}): {source}")]
    Com {
        context: &'static str,
        #[source]
        source: windows::core::Error,
    },
    #[error("atalho inválido: {0}")]
    InvalidHotkey(String),
    #[error("{0}")]
    Message(String),
}
