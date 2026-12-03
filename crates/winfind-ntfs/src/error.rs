//! Erros do motor de indexação NTFS (`winfind-ntfs`).

use thiserror::Error;

#[derive(Debug, Error)]
pub enum NtfsError {
    #[error("acesso negado ao volume {volume} (necessita privilégio de administrador)")]
    AccessDenied { volume: String },
    #[error("falha Win32 em {api} no volume {volume}: código {code}")]
    Win32 {
        volume: String,
        api: &'static str,
        code: u32,
    },
    #[error("journal USN expirado ou resetado no volume {volume}")]
    JournalReset { volume: String },
}
