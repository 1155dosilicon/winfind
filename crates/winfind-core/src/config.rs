//! Configuração do `winfind` armazenada em `%LOCALAPPDATA%\winfind\config.toml`.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::CoreError;

/// Efeito de fundo DWM da janela principal.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BackdropMode {
    #[default]
    Mica,
    Acrylic,
    Solid,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HotkeyConfig {
    /// Atalho principal registrado via `RegisterHotKey` (ex.: `"Alt+Space"`, `"Ctrl+Space"`).
    pub toggle: String,
    /// Se `true`, instala `WH_KEYBOARD_LL` para interceptar `Win+R`.
    pub intercept_win_r: bool,
    /// Se `true`, instala `WH_KEYBOARD_LL` para interceptar `Win+S`.
    pub intercept_win_s: bool,
}

impl Default for HotkeyConfig {
    fn default() -> Self {
        Self {
            toggle: "Alt+Space".into(),
            intercept_win_r: false,
            intercept_win_s: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppearanceConfig {
    pub backdrop: BackdropMode,
    /// Número máximo de resultados visíveis simultaneamente (entre 4 e 12).
    pub max_visible_results: usize,
    /// Largura da janela em DIPs (96 DPI).
    pub window_width: u32,
    pub show_extensions: bool,
}

impl Default for AppearanceConfig {
    fn default() -> Self {
        Self {
            backdrop: BackdropMode::Mica,
            max_visible_results: 9,
            window_width: 680,
            show_extensions: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SearchConfig {
    /// Quantidade máxima de resultados retornados por consulta.
    pub max_results: usize,
    /// Pastas completamente ignoradas durante a busca/indexação.
    pub excluded_dirs: Vec<String>,
    /// Pastas penalizadas no ranking (ainda pesquisáveis, mas ficam abaixo de arquivos do usuário).
    pub deprioritized_dirs: Vec<String>,
    /// Pastas usadas no modo fallback (sem admin ou volumes não-NTFS).
    pub fallback_dirs: Vec<PathBuf>,
    /// Letras de volume NTFS a indexar (vazio = detecta automaticamente todos os volumes NTFS fixos).
    pub index_volumes: Vec<String>,
}

impl Default for SearchConfig {
    fn default() -> Self {
        Self {
            max_results: 30,
            excluded_dirs: vec![
                "$Recycle.Bin".into(),
                "System Volume Information".into(),
                "$WinREAgent".into(),
                r"Windows\WinSxS".into(),
            ],
            deprioritized_dirs: vec![
                "node_modules".into(),
                ".git".into(),
                "target".into(),
                r"AppData\Local\Temp".into(),
                "Windows".into(),
            ],
            fallback_dirs: default_fallback_dirs(),
            index_volumes: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TerminalConfig {
    /// Shell usado no prefixo `>`: `"powershell"` (padrão), `"pwsh"`, `"cmd"` ou caminho completo.
    pub shell: String,
}

impl Default for TerminalConfig {
    fn default() -> Self {
        Self {
            shell: "powershell".into(),
        }
    }
}

/// Configuração completa do `winfind`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub hotkey: HotkeyConfig,
    pub appearance: AppearanceConfig,
    pub search: SearchConfig,
    pub terminal: TerminalConfig,
}

impl Config {
    /// Diretório de dados local (`%LOCALAPPDATA%\winfind`).
    pub fn data_dir() -> PathBuf {
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            return PathBuf::from(local).join("winfind");
        }
        if let Some(profile) = std::env::var_os("USERPROFILE") {
            return PathBuf::from(profile)
                .join("AppData")
                .join("Local")
                .join("winfind");
        }
        PathBuf::from("winfind-data")
    }

    /// Caminho padrão de `config.toml`.
    pub fn config_path() -> PathBuf {
        Self::data_dir().join("config.toml")
    }

    /// Caminho padrão do banco local de *frecency*.
    pub fn frecency_path() -> PathBuf {
        Self::data_dir().join("frecency.json")
    }

    /// Carrega a configuração de um caminho específico.
    pub fn load_from_path(path: &Path) -> Result<Self, CoreError> {
        let text = std::fs::read_to_string(path).map_err(|source| CoreError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        let text = text.strip_prefix('\u{FEFF}').unwrap_or(&text);
        let mut cfg: Self = toml::from_str(text).map_err(|source| CoreError::ConfigParse {
            path: path.to_path_buf(),
            source,
        })?;
        cfg.sanitize();
        Ok(cfg)
    }

    /// Salva a configuração em um caminho específico (escrita atômica).
    pub fn save_to_path(&self, path: &Path) -> Result<(), CoreError> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent).map_err(|source| CoreError::Io {
                path: parent.to_path_buf(),
                source,
            })?;
        }
        let body = toml::to_string_pretty(self)?;
        crate::frecency::write_atomic(path, &body)
    }

    /// Carrega `%LOCALAPPDATA%\winfind\config.toml`, criando um arquivo padrão comentado se não existir.
    pub fn load_or_create() -> Self {
        let path = Self::config_path();
        if !path.exists() {
            if let Some(parent) = path.parent()
                && !parent.as_os_str().is_empty()
            {
                let _ = std::fs::create_dir_all(parent);
            }
            let _ = crate::frecency::write_atomic(&path, &Self::default_toml_commented());
            let mut cfg = Self::default();
            cfg.sanitize();
            return cfg;
        }
        Self::load_from_path(&path).unwrap_or_else(|_| {
            let mut cfg = Self::default();
            cfg.sanitize();
            cfg
        })
    }

    /// Normaliza limites numéricos e campos vazios para valores seguros.
    pub fn sanitize(&mut self) {
        self.hotkey.toggle = self.hotkey.toggle.trim().to_string();
        if self.hotkey.toggle.is_empty() {
            self.hotkey.toggle = HotkeyConfig::default().toggle;
        }
        self.terminal.shell = self.terminal.shell.trim().to_string();
        if self.terminal.shell.is_empty() {
            self.terminal.shell = TerminalConfig::default().shell;
        }
        self.appearance.max_visible_results = self.appearance.max_visible_results.clamp(4, 12);
        self.appearance.window_width = self.appearance.window_width.clamp(480, 1100);
        self.search.max_results = self.search.max_results.clamp(10, 100);
    }

    /// Arquivo TOML padrão com comentários úteis em português.
    pub fn default_toml_commented() -> String {
        let mut out = String::from(
            "# Configuração do winfind\n\
             # Salve, feche (bandeja -> Sair) e reabra o winfind para aplicar mudanças.\n\n\
             [hotkey]\n\
             # Atalho global padrão (RegisterHotKey). Exemplos: \"Alt+Space\", \"Ctrl+Space\"\n\
             toggle = \"Alt+Space\"\n\
             # Ativa hook leve (WH_KEYBOARD_LL) para interceptar Win+R / Win+S\n\
             intercept_win_r = false\n\
             intercept_win_s = false\n\n\
             [appearance]\n\
             # Opções: \"mica\", \"acrylic\", \"solid\"\n\
             backdrop = \"mica\"\n\
             max_visible_results = 9\n\
             window_width = 680\n\
             show_extensions = true\n\n\
             [search]\n\
             max_results = 30\n\
             # Deixe vazio para indexar automaticamente todos os volumes NTFS locais\n\
             index_volumes = []\n\
             excluded_dirs = [\n\
                 \"$Recycle.Bin\",\n\
                 \"System Volume Information\",\n\
                 \"$WinREAgent\",\n\
                 'Windows\\WinSxS',\n\
             ]\n\
             deprioritized_dirs = [\n\
                 \"node_modules\",\n\
                 \".git\",\n\
                 \"target\",\n\
                 'AppData\\Local\\Temp',\n\
                 \"Windows\",\n\
             ]\n",
        );
        let fallback = default_fallback_dirs();
        if fallback.is_empty() {
            out.push_str("# Pastas usadas no modo fallback (sem admin ou volumes não-NTFS)\nfallback_dirs = []\n");
        } else {
            out.push_str("fallback_dirs = [\n");
            for dir in fallback {
                let escaped = dir.to_string_lossy().replace('\\', "\\\\");
                out.push_str(&format!("    \"{escaped}\",\n"));
            }
            out.push_str("]\n");
        }
        out.push_str(
            "\n[terminal]\n\
             # Opções: \"powershell\", \"pwsh\", \"cmd\" ou caminho para um executável\n\
             shell = \"powershell\"\n",
        );
        out
    }
}

fn default_fallback_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(profile) = std::env::var_os("USERPROFILE") {
        let base = PathBuf::from(profile);
        for sub in ["Desktop", "Documents", "Downloads"] {
            let p = base.join(sub);
            if p.exists() {
                dirs.push(p);
            }
        }
    }
    dirs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_commented_toml_parses_cleanly() {
        let raw = Config::default_toml_commented();
        let parsed: Config = toml::from_str(&raw).expect("default TOML should parse");
        assert_eq!(parsed.hotkey.toggle, "Alt+Space");
        assert!(!parsed.hotkey.intercept_win_r);
        assert_eq!(parsed.appearance.backdrop, BackdropMode::Mica);
    }

    #[test]
    fn roundtrip_save_and_load_in_tempdir() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.toml");
        let mut cfg = Config::default();
        cfg.hotkey.intercept_win_r = true;
        cfg.appearance.max_visible_results = 99;
        cfg.save_to_path(&path).expect("save");
        let loaded = Config::load_from_path(&path).expect("load");
        assert!(loaded.hotkey.intercept_win_r);
        assert_eq!(loaded.appearance.max_visible_results, 12);
    }

    #[test]
    fn loads_config_with_utf8_bom_and_sanitizes_empty_fields() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.toml");
        let body = "\u{FEFF}[hotkey]\ntoggle = \"   \"\n[terminal]\nshell = \"\"\n[appearance]\nwindow_width = 100\n";
        std::fs::write(&path, body).expect("write");
        let loaded = Config::load_from_path(&path).expect("load with BOM");
        assert_eq!(loaded.hotkey.toggle, "Alt+Space");
        assert_eq!(loaded.terminal.shell, "powershell");
        assert_eq!(loaded.appearance.window_width, 480);
    }

    #[test]
    fn default_commented_toml_always_contains_fallback_dirs() {
        let raw = Config::default_toml_commented();
        assert!(raw.contains("fallback_dirs ="));
    }
}
