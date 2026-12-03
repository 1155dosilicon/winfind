//! Modelos de resultados, ações e ícones compartilhados entre todos os crates.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Categoria semântica de um resultado exibido na lista.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ItemKind {
    Calculator,
    App,
    Command,
    SystemAction,
    Folder,
    File,
    Url,
}

impl ItemKind {
    /// Etiqueta curta exibida à direita do item na UI.
    pub const fn badge(self) -> &'static str {
        match self {
            Self::Calculator => "CALC",
            Self::App => "APP",
            Self::Command => "CMD",
            Self::SystemAction => "SYS",
            Self::Folder => "PASTA",
            Self::File => "ARQ",
            Self::Url => "URL",
        }
    }

    /// Bônus de prioridade por tipo na ordenação da busca unificada.
    pub const fn type_boost(self) -> i64 {
        match self {
            Self::Calculator => 4000,
            Self::App => 600,
            Self::SystemAction => 500,
            Self::Command => 450,
            Self::Url => 400,
            Self::Folder => 120,
            Self::File => 0,
        }
    }
}

/// Comandos nativos rápidos do Windows e do próprio `winfind`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SystemCommand {
    Services,
    TaskManager,
    DeviceManager,
    EnvironmentVars,
    ControlPanel,
    RegistryEditor,
    DiskManagement,
    EventViewer,
    NetworkConnections,
    ProgramsAndFeatures,
    Shutdown,
    Restart,
    Sleep,
    Hibernate,
    Lock,
    EmptyRecycleBin,
    ReindexNtfs,
    OpenConfig,
}

impl SystemCommand {
    /// Indica se o comando é destrutivo/irreversível e exige proteção extra na busca unificada
    /// e confirmação explícita antes de executar.
    pub const fn is_destructive(self) -> bool {
        matches!(
            self,
            Self::Shutdown | Self::Restart | Self::Sleep | Self::Hibernate | Self::EmptyRecycleBin
        )
    }
}

/// Ação executada quando o usuário ativa um resultado.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Action {
    /// Abre um arquivo, pasta ou executável (des-elevado por padrão).
    OpenPath {
        path: PathBuf,
        #[serde(default)]
        args: Option<String>,
        #[serde(default)]
        working_dir: Option<PathBuf>,
    },
    /// Abre uma URL ou URI no navegador/manipulador padrão (des-elevado).
    OpenUrl(String),
    /// Executa um comando de terminal/shell (des-elevado por padrão).
    RunCommand {
        command: String,
        /// Se `true`, mantém a janela do terminal aberta após o comando (`>`).
        keep_open: bool,
    },
    /// Copia um texto diretamente para a área de transferência.
    CopyText(String),
    /// Executa uma ação rápida do sistema Windows ou do próprio `winfind`.
    System(SystemCommand),
}

impl Action {
    /// Caminho revelável no Explorer (`Ctrl+Enter`), se aplicável.
    pub fn reveal_path(&self) -> Option<&Path> {
        match self {
            Self::OpenPath { path, .. } => Some(path.as_path()),
            Self::OpenUrl(_) | Self::RunCommand { .. } | Self::CopyText(_) | Self::System(_) => {
                None
            }
        }
    }

    /// Texto copiado quando o usuário pressiona `Ctrl+C` no item selecionado.
    pub fn copy_value(&self) -> String {
        match self {
            Self::OpenPath { path, .. } => path.to_string_lossy().into_owned(),
            Self::OpenUrl(url) => url.clone(),
            Self::RunCommand { command, .. } => command.clone(),
            Self::CopyText(text) => text.clone(),
            Self::System(cmd) => format!("{cmd:?}"),
        }
    }
}

/// Ícones vetoriais/nativos desenhados diretamente pela UI quando não há arquivo associado.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BuiltinIcon {
    Calculator,
    Terminal,
    System,
    Url,
    App,
    File,
}

/// Chave usada pelo carregador assíncrono de ícones (`SHGetFileInfoW` + cache LRU).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum IconKey {
    /// Ícone específico de um arquivo/atalho (ex.: `.exe`, `.lnk`, `.ico`).
    Path(PathBuf),
    /// Ícone genérico da extensão via `SHGFI_USEFILEATTRIBUTES` (zero I/O de disco).
    Extension(String),
    /// Ícone padrão de pasta via `FILE_ATTRIBUTE_DIRECTORY` (zero I/O de disco).
    Folder,
    /// Ícone embutido da UI.
    Builtin(BuiltinIcon),
}

impl IconKey {
    /// Escolhe a estratégia mais eficiente de ícone para um caminho de arquivo ou pasta.
    pub fn for_path(path: &Path, is_dir: bool) -> Self {
        if is_dir {
            return Self::Folder;
        }
        if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
            let lower = ext.to_ascii_lowercase();
            if matches!(
                lower.as_str(),
                "exe" | "lnk" | "ico" | "msc" | "cpl" | "url"
            ) {
                return Self::Path(path.to_path_buf());
            }
            return Self::Extension(format!(".{lower}"));
        }
        Self::Builtin(BuiltinIcon::File)
    }
}

/// Item retornado por um provedor e exibido na lista de resultados.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchItem {
    /// Identificador estável usado para *frecency* e deduplicação.
    pub id: String,
    /// Linha principal (nome do app, arquivo, pasta ou resultado da conta).
    pub title: String,
    /// Linha secundária (diretório pai, comando ou descrição).
    pub subtitle: String,
    pub kind: ItemKind,
    /// Pontuação final (maior = melhor).
    pub score: i64,
    /// Índices de caracteres em `title` que deram match (para destaque na UI).
    pub match_positions: Vec<u16>,
    pub action: Action,
    pub icon_key: IconKey,
}
