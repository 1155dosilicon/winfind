//! Trait comum para todos os provedores de resultados.

use crate::cancel::CancelToken;
use crate::model::SearchItem;
use crate::query::ParsedQuery;

/// Contrato implementado por todos os provedores (apps, calc, winrun, system, ntfs).
pub trait Provider: Send + Sync {
    /// Nome único do provedor (usado em logs e benchmarks).
    fn name(&self) -> &str;

    /// Acrescenta resultados compatíveis com `q` em `out`, abortando cedo se `cancel` for sinalizado.
    fn search(&self, q: &ParsedQuery, cancel: &CancelToken, out: &mut Vec<SearchItem>);

    /// Recarrega dados em cache quando solicitado (ex.: botão Reindexar na bandeja).
    fn refresh(&self) {}
}
