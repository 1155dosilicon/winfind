//! Cancelamento cooperativo de buscas baseado em contador de geração atômico.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// Emissor de tokens de cancelamento. Cada nova busca incrementa a geração,
/// invalidando instantaneamente tokens anteriores sem alocações por verificação.
#[derive(Debug, Clone)]
pub struct CancelSource {
    generation: Arc<AtomicU64>,
}

impl CancelSource {
    pub fn new() -> Self {
        Self {
            generation: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Cancela buscas anteriores e retorna um token válido para a nova geração.
    pub fn next_token(&self) -> CancelToken {
        let next_gen = self
            .generation
            .fetch_add(1, Ordering::AcqRel)
            .wrapping_add(1);
        CancelToken {
            expected: next_gen,
            current: Arc::clone(&self.generation),
        }
    }

    /// Cancela qualquer busca em andamento.
    pub fn cancel_all(&self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
    }

    /// Geração atual.
    pub fn current_generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }
}

impl Default for CancelSource {
    fn default() -> Self {
        Self::new()
    }
}

/// Token leve verificado periodicamente durante provedores e varreduras NTFS.
#[derive(Debug, Clone)]
pub struct CancelToken {
    expected: u64,
    current: Arc<AtomicU64>,
}

impl CancelToken {
    /// Token que nunca é cancelado (útil em testes e benchmarks).
    pub fn never() -> Self {
        Self {
            expected: 0,
            current: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Retorna `true` se uma busca mais nova já foi disparada.
    #[inline]
    pub fn is_cancelled(&self) -> bool {
        self.current.load(Ordering::Relaxed) != self.expected
    }

    /// Número da geração associada a este token.
    #[inline]
    pub fn generation(&self) -> u64 {
        self.expected
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn next_token_cancels_previous() {
        let src = CancelSource::new();
        let t1 = src.next_token();
        assert!(!t1.is_cancelled());
        let t2 = src.next_token();
        assert!(t1.is_cancelled());
        assert!(!t2.is_cancelled());
        src.cancel_all();
        assert!(t2.is_cancelled());
    }

    #[test]
    fn never_token_stays_active() {
        let t = CancelToken::never();
        assert!(!t.is_cancelled());
    }
}
