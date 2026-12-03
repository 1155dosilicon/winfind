//! Fuzzy matcher e normalização (folding) rápida para buscas instantâneas.
//!
//! Este módulo expõe o contrato estável usado por `winfind-ntfs` e `winfind-providers`.
//!
//! Estratégia:
//! - [`fast_subsequence_match`] é o pré-filtro sem alocações rodado no laço da varredura
//!   NTFS (500k+ entradas); decide apenas "é subsequência?".
//! - [`fuzzy_match`] usa programação dinâmica (estilo fzf/Sublime/Smith-Waterman) para
//!   escolher a *melhor* subsequência, com bônus de início de palavra, camelCase,
//!   consecutividade e match exato de caixa. Candidatos muito longos (> 256 `char`)
//!   caem num caminho guloso seguro, sempre sem `panic!`.
//! - [`fuzzy_match_terms`] combina vários termos (todos precisam casar).

/// Resultado de um match fuzzy bem-sucedido.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FuzzyMatch {
    /// Pontuação do match (maior = mais relevante).
    pub score: i64,
    /// Índices de caracteres (`char`, 0-based) no texto candidato que deram match,
    /// em ordem estritamente crescente.
    pub positions: Vec<u16>,
}

// --- Pesos do modelo de pontuação -------------------------------------------------

/// Pontuação base por caractere casado.
const SCORE_PER_CHAR: i64 = 16;
/// Bônus por casar no início do candidato ou logo após um separador (` `, `-`, `_`, `.`, `\`, `/`, `(`, `[`, ...).
const BONUS_WORD_START: i64 = 40;
/// Bônus por casar numa transição camelCase / letra após dígito (`aB`, `2Name`).
const BONUS_CAMEL: i64 = 30;
/// Bônus por casar imediatamente após outro caractere casado.
const BONUS_CONSECUTIVE: i64 = 36;
/// Bônus por casar exatamente a mesma caixa da query (`W` casa `W`, não `w`).
const BONUS_EXACT_CASE: i64 = 6;
/// Bônus por match exato (candidato e query idênticos após folding).
const BONUS_EXACT_MATCH: i64 = 150;
/// Bônus por match de prefixo (query casa os primeiros `char`s do candidato).
const BONUS_PREFIX: i64 = 80;
/// Penalidade por caractere pulado entre dois caracteres casados.
const GAP_PENALTY: i64 = 5;
/// Penalidade por caractere pulado antes do primeiro match.
const LEADING_PENALTY_PER_CHAR: i64 = 2;
/// Teto da penalidade inicial.
const MAX_LEADING_PENALTY: i64 = 24;
/// Divisor da penalidade por sobra no fim do candidato após o último match.
const TRAILING_PENALTY_DIV: i64 = 2;
/// Teto da penalidade de sobra final.
const MAX_TRAILING_PENALTY: i64 = 24;
/// Teto da penalidade por sobra total de comprimento do candidato.
const MAX_LENGTH_PENALTY: i64 = 90;
/// Bônus por caractere extra em uma sequência contígua crescente.
const CONSECUTIVE_RUN_BONUS: i64 = 8;
/// Limite de passos do bônus crescente de sequência contígua.
const MAX_CONSECUTIVE_RUN_STEPS: i64 = 8;
/// Candidatos acima deste número de `char`s usam o caminho guloso (DP é O(q*c) em memória).
const MAX_DP_CANDIDATE_CHARS: usize = 256;
/// Sentinela de "impossível" (evita `i64::MIN` em aritmética).
const NEG_INF: i64 = i64::MIN / 4;

/// Normaliza um caractere para minúscula ASCII removendo diacríticos latinos comuns
/// (útil para buscas em português como `servicos` -> `Serviços`, `configuracao` -> `Configuração`).
#[inline]
pub fn fold_char(c: char) -> char {
    if c.is_ascii() {
        return c.to_ascii_lowercase();
    }
    match c {
        'À'..='Å' | 'à'..='å' => 'a',
        'Ç' | 'ç' => 'c',
        'È'..='Ë' | 'è'..='ë' => 'e',
        'Ì'..='Ï' | 'ì'..='ï' => 'i',
        'Ñ' | 'ñ' => 'n',
        'Ò'..='Ö' | 'Ø' | 'ò'..='ö' | 'ø' => 'o',
        'Ù'..='Ü' | 'ù'..='ü' => 'u',
        'Ý' | 'ý' | 'ÿ' | 'Ÿ' => 'y',
        /* 'ß' vira 'ß' (uma letra só em PT-BR não há necessidade de expandir). */
        other => other.to_lowercase().next().unwrap_or(other),
    }
}

/// Aplica [`fold_char`] em toda a string.
pub fn fold_str(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for c in input.chars() {
        out.push(fold_char(c));
    }
    out
}

/// Pré-filtro ultrarrápido de subsequência em bytes já normalizados (UTF-8 folded).
/// Usado no loop interno da varredura NTFS (500k+ arquivos em poucos milissegundos).
/// Não aloca e nunca entra em pânico.
#[inline]
pub fn fast_subsequence_match(folded_query: &[u8], folded_candidate: &[u8]) -> bool {
    if folded_query.is_empty() {
        return true;
    }
    if folded_query.len() > folded_candidate.len() {
        return false;
    }
    // Caminho rápido para queries ASCII (inclui todo PT-BR após `fold_str`):
    // em UTF-8, bytes `< 0x80` nunca aparecem dentro de sequências multi-byte.
    if folded_query.is_ascii() {
        let mut qi = 0usize;
        for &byte in folded_candidate {
            if byte == folded_query[qi] {
                qi += 1;
                if qi == folded_query.len() {
                    return true;
                }
            }
        }
        return false;
    }
    // Queries com caracteres UTF-8 multi-byte: compara caractere a caractere para evitar
    // falsos positivos misturando bytes de codepoints distintos (ex.: "α" em "β±").
    if let (Ok(qs), Ok(cs)) = (
        std::str::from_utf8(folded_query),
        std::str::from_utf8(folded_candidate),
    ) {
        let mut q_chars = qs.chars();
        let Some(mut target) = q_chars.next() else {
            return true;
        };
        for c in cs.chars() {
            if c == target {
                match q_chars.next() {
                    Some(next) => target = next,
                    None => return true,
                }
            }
        }
        return false;
    }
    // Fallback defensivo caso bytes inválidos sejam passados diretamente.
    let mut qi = 0usize;
    for &byte in folded_candidate {
        if byte == folded_query[qi] {
            qi += 1;
            if qi == folded_query.len() {
                return true;
            }
        }
    }
    false
}

/// Executa fuzzy matching de `query` contra `candidate`.
///
/// Retorna `None` se `query` não for subsequência (após folding) de `candidate`.
pub fn fuzzy_match(query: &str, candidate: &str) -> Option<FuzzyMatch> {
    let q_orig: Vec<char> = query.chars().collect();
    let q: Vec<char> = q_orig.iter().copied().map(fold_char).collect();
    if q.is_empty() {
        return Some(FuzzyMatch {
            score: 0,
            positions: Vec::new(),
        });
    }

    let orig: Vec<char> = candidate.chars().collect();
    if q.len() > orig.len() {
        return None;
    }
    let folded: Vec<char> = orig.iter().copied().map(fold_char).collect();

    let smart_case = q_orig.iter().any(|c| c.is_uppercase());

    // Caminho ótimo (DP) para candidatos razoáveis; guloso e seguro para os muito longos.
    let mut positions = if orig.len() <= MAX_DP_CANDIDATE_CHARS {
        optimal_positions(&q_orig, &q, &orig, &folded, smart_case)?
    } else {
        greedy_positions(&q, &folded)?
    };

    let mut score = score_positions(&q_orig, &q, &orig, &folded, &positions, smart_case);

    // Se a query casa diretamente o prefixo do candidato, garante que o bônus global
    // `BONUS_PREFIX` / `BONUS_EXACT_MATCH` participe da escolha ótima das posições.
    if folded.len() >= q.len() && folded[..q.len()] == q[..] {
        let prefix_positions: Vec<usize> = (0..q.len()).collect();
        let prefix_score =
            score_positions(&q_orig, &q, &orig, &folded, &prefix_positions, smart_case);
        if prefix_score >= score {
            score = prefix_score;
            positions = prefix_positions;
        }
    }

    Some(FuzzyMatch {
        score,
        positions: to_u16_positions(&positions),
    })
}

/// Faz match de múltiplos termos separados por espaço contra `candidate`.
///
/// Todos os termos precisam casar; as pontuações são somadas e as posições combinadas
/// (ordenadas e sem duplicatas).
pub fn fuzzy_match_terms(terms: &[String], candidate: &str) -> Option<FuzzyMatch> {
    if terms.is_empty() {
        return Some(FuzzyMatch {
            score: 0,
            positions: Vec::new(),
        });
    }
    if terms.len() == 1 {
        return fuzzy_match(&terms[0], candidate);
    }
    let mut total_score = 0i64;
    let mut positions = Vec::new();
    for term in terms {
        let m = fuzzy_match(term, candidate)?;
        total_score = total_score.saturating_add(m.score);
        positions.extend(m.positions);
    }
    positions.sort_unstable();
    positions.dedup();
    Some(FuzzyMatch {
        score: total_score,
        positions,
    })
}

// --- Internos ---------------------------------------------------------------------

/// Bônus posicional do caractere `j` do candidato original.
#[inline]
fn position_bonus(orig: &[char], j: usize) -> i64 {
    if j == 0 {
        return BONUS_WORD_START;
    }
    let prev = orig[j - 1];
    let curr = orig[j];
    if !prev.is_alphanumeric() {
        // Separadores (` `, `-`, `_`, `.`, `\`, `/`, `(`, `[`, emoji, ...) iniciam palavra.
        return BONUS_WORD_START;
    }
    if prev.is_lowercase() && curr.is_uppercase() {
        return BONUS_CAMEL;
    }
    if prev.is_numeric() && curr.is_alphabetic() {
        return BONUS_CAMEL;
    }
    0
}

/// Bônus por casar exatamente a caixa original da query (smart-case: só pontua
/// quando a query contém ao menos uma letra maiúscula, evitando penalizar `README`/`WinFind`
/// em buscas minúsculas).
#[inline]
fn exact_case_bonus(q_char: char, c_char: char, smart_case: bool) -> i64 {
    if smart_case && q_char == c_char {
        BONUS_EXACT_CASE
    } else {
        0
    }
}

/// Conversão segura de posições `usize` para `u16`, garantindo ordem estritamente crescente.
fn to_u16_positions(positions: &[usize]) -> Vec<u16> {
    let mut out = Vec::with_capacity(positions.len());
    for &p in positions {
        let clamped = p.min(u16::MAX as usize) as u16;
        if out.last().is_none_or(|&last| clamped > last) {
            out.push(clamped);
        }
    }
    out
}

/// Backtracking guloso: primeira ocorrência de cada caractere da query. Sempre seguro
/// (a existência da subsequência é decidida pelo próprio laço).
fn greedy_positions(q: &[char], folded: &[char]) -> Option<Vec<usize>> {
    let mut positions = Vec::with_capacity(q.len());
    let mut qi = 0usize;
    for (ci, &fc) in folded.iter().enumerate() {
        if qi == q.len() {
            break;
        }
        if fc == q[qi] {
            positions.push(ci);
            qi += 1;
        }
    }
    (qi == q.len()).then_some(positions)
}

/// Programação dinâmica O(query × candidato) tempo e memória que encontra a subsequência
/// de pontuação máxima segundo os bônus/penalidades deste módulo.
///
/// `prev[j]` = melhor pontuação casando `q[0..=i]` com `q[i]` fixado em `j`.
/// Transições: (a) consecutiva a partir de `j-1` (com [`BONUS_CONSECUTIVE`]);
/// (b) com gap a partir do melhor `j' < j`, decaindo [`GAP_PENALTY`] por caractere pulado.
fn optimal_positions(
    q_orig: &[char],
    q: &[char],
    orig: &[char],
    folded: &[char],
    smart_case: bool,
) -> Option<Vec<usize>> {
    let qn = q.len();
    let cn = folded.len();
    if qn > cn {
        return None;
    }

    let mut bonuses = Vec::with_capacity(cn);
    for j in 0..cn {
        bonuses.push(position_bonus(orig, j));
    }

    let mut prev = vec![NEG_INF; cn];
    let mut cur = vec![NEG_INF; cn];
    let mut prev_run = vec![0u8; cn];
    let mut cur_run = vec![0u8; cn];
    // pred[i * cn + j] = índice do candidato casado por q[i - 1] no melhor caminho até (i, j).
    let mut pred = vec![u16::MAX; qn * cn];

    let mut found = false;
    for j in 0..cn {
        if folded[j] == q[0] {
            let lead = (j as i64 * LEADING_PENALTY_PER_CHAR).min(MAX_LEADING_PENALTY);
            cur[j] = SCORE_PER_CHAR + bonuses[j] + exact_case_bonus(q_orig[0], orig[j], smart_case)
                - lead;
            cur_run[j] = 0;
            found = true;
        }
    }
    if !found {
        return None;
    }
    core::mem::swap(&mut prev, &mut cur);
    core::mem::swap(&mut prev_run, &mut cur_run);

    for i in 1..qn {
        cur.fill(NEG_INF);
        cur_run.fill(0);
        // Melhor predecessor sofrendo gap: max_{j' <= j-1} (prev[j'] - GAP_PENALTY * (j - 1 - j')).
        let mut best_gap = NEG_INF;
        let mut best_gap_idx = 0usize;
        let mut row_found = false;

        for j in 0..cn {
            if j > 0 {
                let decayed = best_gap.saturating_sub(GAP_PENALTY);
                let candidate = prev[j - 1];
                if candidate >= decayed {
                    best_gap = candidate;
                    best_gap_idx = j - 1;
                } else {
                    best_gap = decayed;
                }
            }
            if folded[j] != q[i] {
                continue;
            }

            let mut best_score = NEG_INF;
            let mut best_pred = u16::MAX;
            let mut best_run_steps = 0u8;

            if best_gap > NEG_INF / 2 {
                let s = best_gap
                    + SCORE_PER_CHAR
                    + bonuses[j]
                    + exact_case_bonus(q_orig[i], orig[j], smart_case);
                if s > best_score {
                    best_score = s;
                    best_pred = best_gap_idx as u16;
                    best_run_steps = 0;
                }
            }
            if j > 0 && prev[j - 1] > NEG_INF / 2 {
                let prev_steps = prev_run[j - 1];
                let run_bonus = if i64::from(prev_steps) < MAX_CONSECUTIVE_RUN_STEPS {
                    CONSECUTIVE_RUN_BONUS
                } else {
                    0
                };
                let s = prev[j - 1]
                    + SCORE_PER_CHAR
                    + BONUS_CONSECUTIVE
                    + run_bonus
                    + bonuses[j]
                    + exact_case_bonus(q_orig[i], orig[j], smart_case);
                if s > best_score {
                    best_score = s;
                    best_pred = (j - 1) as u16;
                    best_run_steps = prev_steps.saturating_add(1);
                }
            }

            if best_score > NEG_INF / 2 {
                cur[j] = best_score;
                cur_run[j] = best_run_steps;
                pred[i * cn + j] = best_pred;
                row_found = true;
            }
        }

        if !row_found {
            return None;
        }
        core::mem::swap(&mut prev, &mut cur);
        core::mem::swap(&mut prev_run, &mut cur_run);
    }

    let mut best_j = usize::MAX;
    let mut best_score = NEG_INF;
    for (j, &s) in prev.iter().enumerate() {
        if s <= NEG_INF / 2 {
            continue;
        }
        let trailing = cn.saturating_sub(j + 1);
        let adjusted = s - ((trailing as i64) / TRAILING_PENALTY_DIV).min(MAX_TRAILING_PENALTY);
        if adjusted > best_score {
            best_score = adjusted;
            best_j = j;
        }
    }
    if best_j == usize::MAX || best_score <= NEG_INF / 2 {
        return None;
    }

    let mut positions = vec![0usize; qn];
    let mut j = best_j;
    positions[qn - 1] = j;
    for i in (1..qn).rev() {
        let p = pred[i * cn + j];
        if p == u16::MAX {
            return None;
        }
        j = usize::from(p);
        positions[i - 1] = j;
    }
    Some(positions)
}

/// Pontuação final de uma subsequência já escolhida. Fonte única de verdade dos pesos,
/// usada tanto pelo caminho DP quanto pelo guloso.
fn score_positions(
    q_orig: &[char],
    q: &[char],
    orig: &[char],
    folded: &[char],
    positions: &[usize],
    smart_case: bool,
) -> i64 {
    if positions.is_empty() || q.is_empty() {
        return 0;
    }

    let mut score = 0i64;
    let mut prev: Option<usize> = None;
    for (i, &j) in positions.iter().enumerate() {
        score += SCORE_PER_CHAR + position_bonus(orig, j);
        if let Some(&qc) = q_orig.get(i) {
            score += exact_case_bonus(qc, orig[j], smart_case);
        }
        if let Some(p) = prev {
            if j == p + 1 {
                score += BONUS_CONSECUTIVE;
            } else {
                score -= GAP_PENALTY * (j - p - 1) as i64;
            }
        }
        prev = Some(j);
    }

    let first = positions[0];
    let last = *positions.last().unwrap_or(&first);
    score -= (first as i64 * LEADING_PENALTY_PER_CHAR).min(MAX_LEADING_PENALTY);
    let trailing = folded.len().saturating_sub(last + 1);
    score -= ((trailing as i64) / TRAILING_PENALTY_DIV).min(MAX_TRAILING_PENALTY);
    score -= (folded.len().saturating_sub(q.len()) as i64).min(MAX_LENGTH_PENALTY);

    // Bônus crescente por sequências contíguas (`foo` << `f_o_o`, e `find` > `f_i_n_d`).
    let mut run = 1i64;
    for pair in positions.windows(2) {
        if pair[1] == pair[0] + 1 {
            run += 1;
        } else {
            if run > 1 {
                score += (run - 1).min(MAX_CONSECUTIVE_RUN_STEPS) * CONSECUTIVE_RUN_BONUS;
            }
            run = 1;
        }
    }
    if run > 1 {
        score += (run - 1).min(MAX_CONSECUTIVE_RUN_STEPS) * CONSECUTIVE_RUN_BONUS;
    }

    let folded_query_matches_candidate =
        q.len() == folded.len() && q.iter().zip(folded).all(|(a, b)| a == b);
    let is_prefix = first == 0
        && positions.last().copied() == Some(q.len() - 1)
        && positions.windows(2).all(|pair| pair[1] == pair[0] + 1);

    if folded_query_matches_candidate {
        score += BONUS_EXACT_MATCH;
    } else if is_prefix {
        score += BONUS_PREFIX;
    }

    score
}

#[cfg(test)]
mod tests {
    use super::*;

    fn match_of(query: &str, candidate: &str) -> FuzzyMatch {
        fuzzy_match(query, candidate).expect("esperava match")
    }

    fn positions_of(query: &str, candidate: &str) -> Vec<u16> {
        match_of(query, candidate).positions
    }

    fn assert_strictly_increasing(positions: &[u16]) {
        for pair in positions.windows(2) {
            assert!(pair[0] < pair[1], "posições fora de ordem: {positions:?}");
        }
    }

    #[test]
    fn fold_removes_portuguese_accents() {
        assert_eq!(
            fold_str("Serviços de Configuração"),
            "servicos de configuracao"
        );
        assert_eq!(fold_str("ÁÀÂÃÉÊÍÓÔÕÚÜÇÑ"), "aaaaeeiooouucn");
        assert_eq!(fold_str("áàâãéêíóôõúüçñ"), "aaaaeeiooouucn");
        assert_eq!(fold_char('A'), 'a');
        assert_eq!(fold_char('ç'), 'c');
        assert_eq!(fold_char('?'), '?');
    }

    #[test]
    fn fold_is_idempotent() {
        let once = fold_str("Ação Rápida – Configuração ŸÿÝý");
        assert_eq!(fold_str(&once), once);
        assert_eq!(fold_char('Ÿ'), 'y');
        for cp in 0u32..=0x024F {
            if let Some(c) = char::from_u32(cp) {
                let f1 = fold_char(c);
                assert_eq!(
                    fold_char(f1),
                    f1,
                    "fold_char não idempotente para U+{cp:04X}"
                );
            }
        }
    }

    #[test]
    fn fast_subsequence_does_not_false_positive_multibyte() {
        let q = fold_str("α");
        let c = fold_str("β±");
        assert!(!fast_subsequence_match(q.as_bytes(), c.as_bytes()));
        assert!(fast_subsequence_match(
            fold_str("αβ").as_bytes(),
            fold_str("xαyβz").as_bytes()
        ));
    }

    #[test]
    fn lowercase_query_prefers_uppercase_prefix_over_later_lowercase() {
        let m = match_of("readme", "README_readme.md");
        assert_eq!(m.positions, vec![0, 1, 2, 3, 4, 5]);
        let other = match_of("readme", "README_other.md");
        assert!(m.score >= other.score - 2);
    }

    #[test]
    fn empty_query_matches_everything() {
        let m = match_of("", "qualquer coisa");
        assert_eq!(m.score, 0);
        assert!(m.positions.is_empty());
        assert!(fuzzy_match("", "").is_some());
    }

    #[test]
    fn query_longer_than_candidate_is_none() {
        assert!(fuzzy_match("winfind", "win").is_none());
        assert!(fuzzy_match("abc", "").is_none());
    }

    #[test]
    fn non_subsequence_returns_none() {
        assert!(fuzzy_match("zzz", "abc").is_none());
        assert!(fuzzy_match("wf", "find").is_none());
    }

    #[test]
    fn exact_and_prefix_beat_scattered() {
        let exact = match_of("calc", "calc");
        let prefix = match_of("calc", "calculadora");
        let scattered = match_of("calc", "c_a_l_c_x");
        assert!(
            exact.score > prefix.score,
            "exato {} prefixo {}",
            exact.score,
            prefix.score
        );
        assert!(
            prefix.score > scattered.score,
            "prefixo {} espalhado {}",
            prefix.score,
            scattered.score
        );
    }

    #[test]
    fn prefers_word_starts_over_earlier_interior_chars() {
        // `w` de "win" e `f` de "find" valem mais que qualquer letra interior.
        assert_eq!(positions_of("wf", "my_win_find"), vec![3, 7]);
    }

    #[test]
    fn optimal_beats_greedy() {
        // Guloso casaria w@1 e f@3; o ótimo casa o início de palavra w@6 + f@7 contíguo.
        let m = match_of("wf", "swift_wf_file");
        assert_eq!(m.positions, vec![6, 7]);

        // Guloso casaria a@0/b@5; o ótimo prefere o par contíguo em início de palavra.
        let m = match_of("ab", "a_x_ab");
        assert_eq!(m.positions, vec![4, 5]);
    }

    #[test]
    fn separators_start_a_new_word() {
        let with_sep = match_of("md", "my-docs");
        let without = match_of("md", "mydocs");
        assert_eq!(with_sep.positions, vec![0, 3]);
        assert!(
            with_sep.score > without.score,
            "separador {} vs sem separador {}",
            with_sep.score,
            without.score
        );
        assert_eq!(positions_of("pf", "program files"), vec![0, 8]);
        assert_eq!(positions_of("ct", "config\\.toml"), vec![0, 8]);
    }

    #[test]
    fn camel_case_boundary_is_preferred() {
        let camel = match_of("gc", "getConfig");
        assert_eq!(camel.positions, vec![0, 3]);
        let flat = match_of("gc", "getconfig");
        assert!(
            camel.score > flat.score,
            "camelCase {} vs minúsculas {}",
            camel.score,
            flat.score
        );
    }

    #[test]
    fn exact_case_match_scores_higher() {
        let exact_case = match_of("Win", "WinFind");
        let lower = match_of("win", "WinFind");
        assert_eq!(exact_case.positions, lower.positions);
        assert!(
            exact_case.score > lower.score,
            "caixa exata {} vs minúscula {}",
            exact_case.score,
            lower.score
        );
    }

    #[test]
    fn consecutive_run_beats_scattered() {
        let run = match_of("find", "find.exe");
        let scat = match_of("find", "f_i_n_d");
        assert!(
            run.score > scat.score,
            "contíguo {} vs espalhado {}",
            run.score,
            scat.score
        );
    }

    #[test]
    fn positions_strictly_increasing_across_cases() {
        let cases = [
            ("wf", "my_win_find"),
            ("calc", "calculadora"),
            ("abc", "a_b_c"),
            ("ção", "configuração"),
            ("xp", "xp.exe"),
            ("em", "some_file_name.txt"),
        ];
        for (query, candidate) in cases {
            let m = match_of(query, candidate);
            assert_strictly_increasing(&m.positions);
            let max = candidate.chars().count().saturating_sub(1) as u16;
            assert!(m.positions.last().copied().unwrap_or(0) <= max);
        }
    }

    #[test]
    fn folds_accents_in_query_and_candidate() {
        let m = match_of("configuracao", "Configuração do sistema");
        assert_eq!(m.positions.len(), "configuracao".len());
        assert_strictly_increasing(&m.positions);
        assert_eq!(
            match_of("SERVIÇOS", "serviços").positions,
            vec![0, 1, 2, 3, 4, 5, 6, 7]
        );
        assert!(fuzzy_match("acao", "Ação").is_some());
        assert!(fuzzy_match("ação", "Acao").is_some());
    }

    #[test]
    fn unicode_and_emoji_inputs_never_panic() {
        assert_eq!(fold_char('😀'), '😀');
        let m = match_of("🎉", "a🎉b");
        assert_eq!(m.positions, vec![1]);
        let m = match_of("😀😀", "😀x😀");
        assert_eq!(m.positions, vec![0, 2]);
        assert!(fuzzy_match("a", "😀").is_none());
        assert!(fuzzy_match("😀", "").is_none());
        assert_eq!(match_of("", "😀🎉").score, 0);
        // Letras de largura total e acentos combinantes não derrubam nada.
        assert!(fuzzy_match("ab", "ａｂ").is_none() || fuzzy_match("ab", "ａｂ").is_some());
        assert!(fuzzy_match("a", "a\u{0301}").is_some());
    }

    #[test]
    fn long_candidate_uses_safe_fallback() {
        let mut candidate = "x".repeat(300);
        candidate.push_str("winfind_target.exe");
        let m = match_of("winfind", &candidate);
        assert_eq!(m.positions.first().copied(), Some(300));
        assert_strictly_increasing(&m.positions);
        assert!(fuzzy_match("zzzz", &candidate).is_none());
    }

    #[test]
    fn pathological_inputs_do_not_panic() {
        let q = "😀".repeat(50);
        let c = "😀".repeat(60);
        let m = match_of(&q, &c);
        assert_eq!(m.positions.len(), 50);
        assert_strictly_increasing(&m.positions);

        let q = "a".repeat(200);
        let c = "a".repeat(700);
        let m = match_of(&q, &c);
        assert_eq!(m.positions.len(), 200);
        assert_strictly_increasing(&m.positions);

        let huge = "ç".repeat(5_000);
        assert!(fuzzy_match("ççç", &huge).is_some());
    }

    #[test]
    fn fast_subsequence_matches_fuzzy_match() {
        assert!(fast_subsequence_match(b"", b""));
        assert!(fast_subsequence_match(b"", b"qualquer"));
        assert!(!fast_subsequence_match(b"abc", b"ab"));
        assert!(fast_subsequence_match(b"wfd", b"winfind.exe"));
        assert!(!fast_subsequence_match(b"xyz", b"winfind.exe"));

        let cases = [
            "my_win_find",
            "calculadora",
            "Configuração",
            "🎉abc",
            "a_b_c_d",
        ];
        let query = "abc";
        let folded_query = fold_str(query);
        for candidate in cases {
            let folded = fold_str(candidate);
            let fast = fast_subsequence_match(folded_query.as_bytes(), folded.as_bytes());
            assert_eq!(
                fast,
                fuzzy_match(query, candidate).is_some(),
                "caso {candidate}"
            );
        }
    }

    #[test]
    fn multi_term_requires_every_term() {
        let terms = vec!["win".to_string(), "find".to_string()];
        let m = fuzzy_match_terms(&terms, "my_win_find").unwrap();
        assert!(m.score > 0);
        assert_strictly_increasing(&m.positions);

        let missing = vec!["win".to_string(), "zzz".to_string()];
        assert!(fuzzy_match_terms(&missing, "my_win_find").is_none());

        let empty: Vec<String> = Vec::new();
        let m = fuzzy_match_terms(&empty, "qualquer").unwrap();
        assert_eq!(m.score, 0);
        assert!(m.positions.is_empty());
    }

    #[test]
    fn multi_term_combines_scores_and_dedups_positions() {
        let terms = vec!["win".to_string(), "win".to_string()];
        let twice = fuzzy_match_terms(&terms, "winfind").unwrap();
        let single = fuzzy_match("win", "winfind").unwrap();
        assert_eq!(twice.positions, vec![0, 1, 2]);
        assert_eq!(twice.score, single.score * 2);

        let terms = vec!["find".to_string(), "win".to_string()];
        let m = fuzzy_match_terms(&terms, "winfind").unwrap();
        assert_eq!(m.positions, vec![0, 1, 2, 3, 4, 5, 6]);
    }
}
