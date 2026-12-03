//! Parser da barra de busca (busca unificada e prefixos `>`, `:`, `/`, `=`).

use crate::fuzzy::fold_str;

/// Modo determinado pelo prefixo da consulta.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum QueryMode {
    /// Busca unificada (apps, arquivos, pastas, calc automático, ações, Win+R).
    Unified,
    /// Prefixo `>`: executa comando no terminal.
    Terminal,
    /// Prefixo `:`: filtra somente ações do sistema.
    System,
    /// Prefixo `/`: filtra somente pastas.
    Folders,
    /// Prefixo `=`: força modo calculadora.
    Calculator,
}

/// Consulta interpretada e compartilhada com todos os provedores.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedQuery {
    /// Texto original digitado pelo usuário.
    pub raw: String,
    /// Modo selecionado pelo prefixo.
    pub mode: QueryMode,
    /// Conteúdo útil após remover o prefixo e espaços nas bordas.
    pub text: String,
    /// Versão normalizada (`fold_str`) de `text`.
    pub folded: String,
    /// Termos individuais (separados por espaço) já normalizados.
    pub terms: Vec<String>,
}

impl ParsedQuery {
    pub fn parse(raw: &str) -> Self {
        let trimmed_start = raw.trim_start();
        let (mode, rest) = if let Some(r) = trimmed_start.strip_prefix('>') {
            (QueryMode::Terminal, r)
        } else if let Some(r) = trimmed_start.strip_prefix(':') {
            (QueryMode::System, r)
        } else if !trimmed_start.starts_with("//")
            && let Some(r) = trimmed_start.strip_prefix('/')
        {
            (QueryMode::Folders, r)
        } else if let Some(r) = trimmed_start.strip_prefix('=') {
            (QueryMode::Calculator, r)
        } else {
            (QueryMode::Unified, trimmed_start)
        };

        let text = rest.trim().to_string();
        let folded = fold_str(&text);
        let terms = folded.split_whitespace().map(str::to_owned).collect();

        Self {
            raw: raw.to_string(),
            mode,
            text,
            folded,
            terms,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty() && self.mode == QueryMode::Unified
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_prefixes_and_terms() {
        let q = ParsedQuery::parse("  > ipconfig /all ");
        assert_eq!(q.mode, QueryMode::Terminal);
        assert_eq!(q.text, "ipconfig /all");
        assert_eq!(q.terms, vec!["ipconfig", "/all"]);

        let q = ParsedQuery::parse(":serviços");
        assert_eq!(q.mode, QueryMode::System);
        assert_eq!(q.folded, "servicos");

        let q = ParsedQuery::parse("/projetos rust");
        assert_eq!(q.mode, QueryMode::Folders);
        assert_eq!(q.terms, vec!["projetos", "rust"]);

        let q = ParsedQuery::parse("=1920/16*9");
        assert_eq!(q.mode, QueryMode::Calculator);
        assert_eq!(q.text, "1920/16*9");
    }

    #[test]
    fn windows_drive_path_stays_unified() {
        let q = ParsedQuery::parse(r"D:\winfind");
        assert_eq!(q.mode, QueryMode::Unified);
        assert_eq!(q.text, r"D:\winfind");
    }

    #[test]
    fn unc_forward_slash_stays_unified() {
        let q = ParsedQuery::parse("//servidor/pasta");
        assert_eq!(q.mode, QueryMode::Unified);
        assert_eq!(q.text, "//servidor/pasta");
    }
}
