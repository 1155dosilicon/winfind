//! Calculadora inline segura (aritmética, porcentagens, bases, unidades e funções).
//!
//! O avaliador é um parser recursivo descendente com limite de profundidade. Nenhuma
//! entrada do usuário pode causar `panic!`: expressões malformadas, divisão por zero e
//! overflow simplesmente resultam em `None` (nenhum item emitido).

use std::f64::consts;

use winfind_core::{
    Action, BuiltinIcon, CancelToken, IconKey, ItemKind, ParsedQuery, Provider, QueryMode,
    SearchItem, fold_str,
};

/// Profundidade máxima de aninhamento aceita (parênteses/funções/unários).
const MAX_DEPTH: usize = 64;
/// Tamanho máximo da expressão em bytes (proteção contra entradas patológicas).
const MAX_INPUT_LEN: usize = 512;
/// Quantidade máxima de tokens produzidos.
const MAX_TOKENS: usize = 512;
/// Identificador estável do item de resultado.
const RESULT_ID: &str = "calc:result";

#[derive(Default)]
pub struct CalcProvider;

impl CalcProvider {
    pub fn new() -> Self {
        Self
    }
}

impl Provider for CalcProvider {
    fn name(&self) -> &str {
        "calc"
    }

    fn search(&self, q: &ParsedQuery, cancel: &CancelToken, out: &mut Vec<SearchItem>) {
        match q.mode {
            QueryMode::Calculator => {}
            QueryMode::Unified => {
                if !looks_like_calculation(&q.text) {
                    return;
                }
            }
            QueryMode::Terminal | QueryMode::System | QueryMode::Folders => return,
        }

        if cancel.is_cancelled() {
            return;
        }

        let expr = q.text.trim();
        let Some(result) = evaluate(expr) else {
            return;
        };

        let subtitle = match &result.detail {
            Some(detail) => format!("{expr} = {detail} — Enter copia"),
            None => format!("{expr} — Enter copia o resultado"),
        };

        out.push(SearchItem {
            id: RESULT_ID.to_string(),
            title: result.display.clone(),
            subtitle,
            kind: ItemKind::Calculator,
            score: ItemKind::Calculator.type_boost() + 1000,
            match_positions: Vec::new(),
            action: Action::CopyText(result.display),
            icon_key: IconKey::Builtin(BuiltinIcon::Calculator),
        });
    }
}

// --- Resultado --------------------------------------------------------------------

struct CalcResult {
    /// Resultado principal exibido como `title` e copiado como texto.
    display: String,
    /// Representações auxiliares exibidas no `subtitle` (`"255 (0b11111111)"`).
    detail: Option<String>,
}

impl CalcResult {
    fn plain(display: String) -> Self {
        Self {
            display,
            detail: None,
        }
    }

    fn detailed(display: String, detail: String) -> Self {
        Self {
            display,
            detail: Some(detail),
        }
    }
}

// --- Ponto de entrada -------------------------------------------------------------

fn evaluate(raw: &str) -> Option<CalcResult> {
    let text = raw.trim();
    if text.is_empty() || text.len() > MAX_INPUT_LEN {
        return None;
    }
    if let Some(result) = literal_only(text) {
        return Some(result);
    }
    if let Some(result) = base_conversion(text) {
        return Some(result);
    }
    if let Some(result) = unit_conversion(text) {
        return Some(result);
    }
    arithmetic(text)
}

/// Detecção conservadora de "isto parece uma conta" usada no modo unificado.
fn looks_like_calculation(text: &str) -> bool {
    let text = text.trim();
    if text.is_empty() || text.len() > MAX_INPUT_LEN {
        return false;
    }

    let lower = fold_str(text);
    // Funções matemáticas explícitas (inclui casos sem dígitos como `sin(pi)` ou `ln(e)`).
    if MATH_WORDS.iter().any(|name| {
        lower
            .strip_prefix(name)
            .is_some_and(|rest| rest.trim_start().starts_with('('))
    }) {
        return true;
    }

    if !text.chars().any(|c| c.is_ascii_digit()) {
        return false;
    }

    if text
        .chars()
        .any(|c| matches!(c, '+' | '*' | '/' | '^' | '%' | '(' | ')' | '<' | '>'))
    {
        return true;
    }

    if lower.contains("0x") || lower.contains("0b") || lower.contains("0o") {
        return true;
    }
    // Palavras de conversão de unidades/bases; "de"/"of" só contam com '%' (evita "2 de 10").
    if [" em ", " to ", " para ", " in ", " como ", " -> ", " = "]
        .iter()
        .any(|kw| lower.contains(kw))
    {
        return true;
    }
    // Subtração "pura" (`2026-12`): só aceita se não houver nenhuma letra, para não
    // confundir nomes de arquivo como `relatorio-2026.pdf`.
    if text.contains('-')
        && text
            .chars()
            .all(|c| c.is_ascii_digit() || matches!(c, '-' | '.' | ',' | '_' | ' '))
    {
        return true;
    }
    false
}

/// Nomes de funções matemáticas reconhecidas pela detecção do modo unificado (espelha `Kw::lookup`).
const MATH_WORDS: [&str; 17] = [
    "sqrt",
    "raiz",
    "abs",
    "round",
    "arredondar",
    "floor",
    "ceil",
    "ln",
    "log10",
    "log2",
    "sin",
    "sen",
    "cos",
    "tan",
    "tg",
    "min",
    "max",
];

// --- Literais numéricos -----------------------------------------------------------

/// Interpreta um literal numérico isolado (`0xFF`, `0b1010`, `0o77`, `42`, `3,14`, `1e3`).
fn parse_number_literal(raw: &str) -> Option<f64> {
    let mut text = raw.trim();
    if text.is_empty() {
        return None;
    }
    let mut sign = 1.0;
    if let Some(rest) = text.strip_prefix('-') {
        sign = -1.0;
        text = rest;
    } else if let Some(rest) = text.strip_prefix('+') {
        text = rest;
    }

    let lower = text.to_ascii_lowercase();
    let (radix, body) = if let Some(rest) = lower.strip_prefix("0x") {
        (16, rest)
    } else if let Some(rest) = lower.strip_prefix("0b") {
        (2, rest)
    } else if let Some(rest) = lower.strip_prefix("0o") {
        (8, rest)
    } else {
        (0, lower.as_str())
    };

    if radix != 0 {
        let digits: String = body.chars().filter(|&c| c != '_').collect();
        if digits.is_empty() || !digits.chars().all(|c| c.is_digit(radix)) {
            return None;
        }
        let value = u64::from_str_radix(&digits, radix).ok()?;
        return Some(sign * value as f64);
    }

    let mut normalized = String::with_capacity(body.len());
    let mut seen_dot = false;
    let mut seen_exp = false;
    for c in body.chars() {
        match c {
            '_' => {}
            ',' | '.' if !seen_dot && !seen_exp => {
                seen_dot = true;
                normalized.push('.');
            }
            '0'..='9' => normalized.push(c),
            'e' if !seen_exp && !normalized.is_empty() => {
                seen_exp = true;
                normalized.push('e');
            }
            '+' | '-' if seen_exp && normalized.ends_with('e') => normalized.push(c),
            _ => return None,
        }
    }
    let value: f64 = normalized.parse().ok()?;
    if !value.is_finite() {
        return None;
    }
    Some(sign * value)
}

/// Interpreta um literal inteiro exato em `i128` (sem passar por `f64`, preservando todos os bits
/// de `0x...`/`0b...`/`0o...` e inteiros grandes).
fn parse_integer_literal(raw: &str) -> Option<(i128, Base)> {
    let mut text = raw.trim();
    if text.is_empty() {
        return None;
    }
    let mut neg = false;
    if let Some(rest) = text.strip_prefix('-') {
        neg = true;
        text = rest;
    } else if let Some(rest) = text.strip_prefix('+') {
        text = rest;
    }

    let lower = text.to_ascii_lowercase();
    let (base, radix, body) = if let Some(rest) = lower.strip_prefix("0x") {
        (Base::Hex, 16, rest)
    } else if let Some(rest) = lower.strip_prefix("0b") {
        (Base::Bin, 2, rest)
    } else if let Some(rest) = lower.strip_prefix("0o") {
        (Base::Oct, 8, rest)
    } else {
        (Base::Dec, 10, lower.as_str())
    };

    let digits: String = body.chars().filter(|&c| c != '_').collect();
    if digits.is_empty() || !digits.chars().all(|c| c.is_digit(radix)) {
        return None;
    }
    let mag = u64::from_str_radix(&digits, radix).ok()?;
    let signed = if neg {
        -i128::from(mag)
    } else {
        i128::from(mag)
    };
    Some((signed, base))
}

/// Expressão composta apenas por um literal: preserva hex/bin/oct (incluindo sinal e >53 bits).
fn literal_only(text: &str) -> Option<CalcResult> {
    if text.chars().any(char::is_whitespace) {
        return None;
    }
    if let Some((integer, base)) = parse_integer_literal(text) {
        if base == Base::Dec {
            return Some(CalcResult::plain(integer.to_string()));
        }
        let display = integer.to_string();
        let detail = match base {
            Base::Hex => format!(
                "{} · {}",
                format_in_base(integer, Base::Hex),
                format_in_base(integer, Base::Bin)
            ),
            Base::Bin => format!(
                "{} · {}",
                format_in_base(integer, Base::Bin),
                format_in_base(integer, Base::Hex)
            ),
            Base::Oct => format!(
                "{} · {}",
                format_in_base(integer, Base::Oct),
                format_in_base(integer, Base::Hex)
            ),
            Base::Dec => unreachable!(),
        };
        return Some(CalcResult::detailed(display, detail));
    }

    let value = parse_number_literal(text)?;
    if !value.is_finite() {
        return None;
    }
    Some(CalcResult::plain(format_number(value)))
}

// --- Conversão de base ------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum Base {
    Dec,
    Hex,
    Bin,
    Oct,
}

fn parse_base_name(raw: &str) -> Option<Base> {
    let name = fold_str(raw.trim());
    Some(match name.as_str() {
        "dec" | "decimal" | "deci" => Base::Dec,
        "hex" | "hexa" | "hexadecimal" => Base::Hex,
        "bin" | "binary" | "binario" => Base::Bin,
        "oct" | "octal" | "octa" => Base::Oct,
        _ => return None,
    })
}

fn format_in_base(value: i128, base: Base) -> String {
    match base {
        Base::Dec => format!("{value}"),
        Base::Hex if value < 0 => format!("-0x{:X}", value.unsigned_abs()),
        Base::Hex => format!("0x{value:X}"),
        Base::Bin if value < 0 => format!("-0b{:b}", value.unsigned_abs()),
        Base::Bin => format!("0b{value:b}"),
        Base::Oct if value < 0 => format!("-0o{:o}", value.unsigned_abs()),
        Base::Oct => format!("0o{value:o}"),
    }
}

/// `255 em hex`, `0xFF em dec`, `10 to bin`, ...
fn base_conversion(text: &str) -> Option<CalcResult> {
    let parts: Vec<&str> = text.split_whitespace().collect();
    if parts.len() != 3 || !is_conversion_keyword(parts[1]) {
        return None;
    }
    let target = parse_base_name(parts[2])?;
    let integer = if let Some((int_val, _)) = parse_integer_literal(parts[0]) {
        int_val
    } else {
        let value = parse_number_literal(parts[0])?;
        if !value.is_finite() || value.fract() != 0.0 || value.abs() > 9.0e18 {
            return None;
        }
        value as i128
    };
    let display = format_in_base(integer, target);
    let alternative = match target {
        Base::Hex => format_in_base(integer, Base::Bin),
        _ => format_in_base(integer, Base::Hex),
    };
    Some(CalcResult::detailed(
        display.clone(),
        format!("{display} ({alternative})"),
    ))
}

// --- Conversão de unidades --------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum UnitKind {
    Length,
    Mass,
    Temperature,
    Data,
    Time,
}

#[derive(Clone, Copy)]
struct UnitDef {
    kind: UnitKind,
    /// Fator para a unidade-base da categoria (ignorado em temperatura).
    factor: f64,
    /// Nome canônico curto usado na exibição.
    name: &'static str,
}

fn is_conversion_keyword(raw: &str) -> bool {
    let word = raw.trim().to_ascii_lowercase();
    matches!(
        word.as_str(),
        "em" | "to" | "para" | "in" | "->" | "=" | "como"
    )
}

fn lookup_unit(raw: &str) -> Option<UnitDef> {
    let name = fold_str(raw.trim());
    let unit = match name.as_str() {
        "km" | "quilometro" | "quilometros" => UnitDef {
            kind: UnitKind::Length,
            factor: 1000.0,
            name: "km",
        },
        "m" | "metro" | "metros" => UnitDef {
            kind: UnitKind::Length,
            factor: 1.0,
            name: "m",
        },
        "cm" => UnitDef {
            kind: UnitKind::Length,
            factor: 0.01,
            name: "cm",
        },
        "mm" => UnitDef {
            kind: UnitKind::Length,
            factor: 0.001,
            name: "mm",
        },
        "mi" | "milha" | "milhas" => UnitDef {
            kind: UnitKind::Length,
            factor: 1609.344,
            name: "mi",
        },
        "in" | "polegada" | "polegadas" => UnitDef {
            kind: UnitKind::Length,
            factor: 0.0254,
            name: "in",
        },
        "ft" | "pe" | "pes" => UnitDef {
            kind: UnitKind::Length,
            factor: 0.3048,
            name: "ft",
        },
        "kg" | "quilo" | "quilos" | "quilograma" | "quilogramas" => UnitDef {
            kind: UnitKind::Mass,
            factor: 1000.0,
            name: "kg",
        },
        "g" | "grama" | "gramas" => UnitDef {
            kind: UnitKind::Mass,
            factor: 1.0,
            name: "g",
        },
        "lb" | "libra" | "libras" => UnitDef {
            kind: UnitKind::Mass,
            factor: 453.592_37,
            name: "lb",
        },
        "b" | "byte" | "bytes" => UnitDef {
            kind: UnitKind::Data,
            factor: 1.0,
            name: "B",
        },
        "kb" => UnitDef {
            kind: UnitKind::Data,
            factor: 1024.0,
            name: "KB",
        },
        "mb" => UnitDef {
            kind: UnitKind::Data,
            factor: 1_048_576.0,
            name: "MB",
        },
        "gb" => UnitDef {
            kind: UnitKind::Data,
            factor: 1_073_741_824.0,
            name: "GB",
        },
        "tb" => UnitDef {
            kind: UnitKind::Data,
            factor: 1_099_511_627_776.0,
            name: "TB",
        },
        "s" | "seg" | "segundo" | "segundos" => UnitDef {
            kind: UnitKind::Time,
            factor: 1.0,
            name: "s",
        },
        "min" | "minuto" | "minutos" => UnitDef {
            kind: UnitKind::Time,
            factor: 60.0,
            name: "min",
        },
        "h" | "hr" | "hora" | "horas" => UnitDef {
            kind: UnitKind::Time,
            factor: 3600.0,
            name: "h",
        },
        "d" | "dia" | "dias" => UnitDef {
            kind: UnitKind::Time,
            factor: 86_400.0,
            name: "d",
        },
        "c" | "celsius" | "°c" => UnitDef {
            kind: UnitKind::Temperature,
            factor: 0.0,
            name: "°C",
        },
        "f" | "fahrenheit" | "°f" => UnitDef {
            kind: UnitKind::Temperature,
            factor: 0.0,
            name: "°F",
        },
        "k" | "kelvin" => UnitDef {
            kind: UnitKind::Temperature,
            factor: 0.0,
            name: "K",
        },
        _ => return None,
    };
    Some(unit)
}

fn temperature_to_celsius(value: f64, unit: &UnitDef) -> f64 {
    match unit.name {
        "°F" => (value - 32.0) * 5.0 / 9.0,
        "K" => value - 273.15,
        _ => value,
    }
}

fn temperature_from_celsius(value: f64, unit: &UnitDef) -> f64 {
    match unit.name {
        "°F" => value * 9.0 / 5.0 + 32.0,
        "K" => value + 273.15,
        _ => value,
    }
}

/// Separa um token colado número+unidade (`"2gb"`, `"32°f"`, `"-10,5km"`) em `(num, unit)`.
fn split_number_and_unit(token: &str) -> Option<(&str, &str)> {
    let mut split_at = None;
    for (idx, ch) in token.char_indices() {
        if ch.is_alphabetic() || ch == '°' {
            // Permite notação científica `1e3km`: 'e'/'E' seguido por dígito ou sinal+dígito pertence ao número.
            if (ch == 'e' || ch == 'E') && idx > 0 {
                let rest = &token[idx + ch.len_utf8()..];
                let after_sign = rest.strip_prefix(['+', '-']).unwrap_or(rest);
                if after_sign
                    .chars()
                    .next()
                    .is_some_and(|n| n.is_ascii_digit())
                {
                    continue;
                }
            }
            split_at = Some(idx);
            break;
        }
    }
    let idx = split_at?;
    if idx == 0 {
        return None;
    }
    Some((&token[..idx], &token[idx..]))
}

/// `100 km em mi`, `32 f em c`, `2 gb em mb`, `2gb em mb`, ...
fn unit_conversion(text: &str) -> Option<CalcResult> {
    let parts: Vec<&str> = text.split_whitespace().collect();
    let (num_str, from_str, to_str) = if parts.len() == 4 && is_conversion_keyword(parts[2]) {
        (parts[0], parts[1], parts[3])
    } else if parts.len() == 3 && is_conversion_keyword(parts[1]) {
        let (n, u) = split_number_and_unit(parts[0])?;
        (n, u, parts[2])
    } else {
        return None;
    };
    let from = lookup_unit(from_str)?;
    let to = lookup_unit(to_str)?;
    if from.kind != to.kind {
        return None;
    }
    let value = parse_number_literal(num_str)?;
    if !value.is_finite() {
        return None;
    }

    let converted = if from.kind == UnitKind::Temperature {
        temperature_from_celsius(temperature_to_celsius(value, &from), &to)
    } else {
        value * from.factor / to.factor
    };
    if !converted.is_finite() {
        return None;
    }

    let formatted = format_number(converted);
    Some(CalcResult::detailed(
        formatted.clone(),
        format!("{formatted} {}", to.name),
    ))
}

// --- Aritmética -------------------------------------------------------------------

/// Valor intermediário: um número ou uma porcentagem "pendente" (`15%` em `800 + 15%`).
#[derive(Clone, Copy, Debug, PartialEq)]
enum Val {
    Num(f64),
    Pct(f64),
}

impl Val {
    /// Converte para número simples (`Pct(15)` -> `0.15`).
    fn num(self) -> f64 {
        match self {
            Self::Num(value) => value,
            Self::Pct(percent) => percent / 100.0,
        }
    }
}

/// Palavras-chave reconhecidas pelo tokenizador.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kw {
    De,
    Of,
    Pi,
    E,
    Sqrt,
    Abs,
    Round,
    Floor,
    Ceil,
    Ln,
    Log10,
    Log2,
    Sin,
    Cos,
    Tan,
    Min,
    Max,
}

impl Kw {
    fn lookup(word: &str) -> Option<Self> {
        Some(match word {
            "de" => Self::De,
            "of" => Self::Of,
            "pi" => Self::Pi,
            "e" => Self::E,
            "sqrt" | "raiz" => Self::Sqrt,
            "abs" => Self::Abs,
            "round" | "arredondar" => Self::Round,
            "floor" => Self::Floor,
            "ceil" => Self::Ceil,
            "ln" => Self::Ln,
            "log10" => Self::Log10,
            "log2" => Self::Log2,
            "sin" | "sen" => Self::Sin,
            "cos" => Self::Cos,
            "tan" | "tg" => Self::Tan,
            "min" => Self::Min,
            "max" => Self::Max,
            _ => return None,
        })
    }

    /// `true` se a palavra pode iniciar um operando (usado para distinguir `%` de módulo
    /// de `%` porcentagem).
    fn starts_operand(self) -> bool {
        !matches!(self, Self::De | Self::Of)
    }

    fn is_function(self) -> bool {
        matches!(
            self,
            Self::Sqrt
                | Self::Abs
                | Self::Round
                | Self::Floor
                | Self::Ceil
                | Self::Ln
                | Self::Log10
                | Self::Log2
                | Self::Sin
                | Self::Cos
                | Self::Tan
                | Self::Min
                | Self::Max
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Tok {
    Num(f64),
    Word(Kw),
    Plus,
    Minus,
    Star,
    Slash,
    Percent,
    Caret,
    Pow,
    Shl,
    Shr,
    LParen,
    RParen,
    Comma,
}

fn starts_operand(tok: Option<Tok>) -> bool {
    match tok {
        Some(Tok::Num(_)) | Some(Tok::LParen) => true,
        Some(Tok::Word(kw)) => kw.starts_operand(),
        _ => false,
    }
}

fn scan_number(chars: &[char], start: usize, comma_decimal: bool) -> Option<(f64, usize)> {
    let len = chars.len();
    let mut i = start;

    // Prefixos de base: 0x, 0b, 0o.
    if chars[i] == '0' && i + 1 < len {
        let prefix = chars[i + 1].to_ascii_lowercase();
        let radix = match prefix {
            'x' => 16,
            'b' => 2,
            'o' => 8,
            _ => 0,
        };
        if radix != 0 {
            let mut digits = String::new();
            let mut j = i + 2;
            while j < len {
                let c = chars[j];
                if c == '_' {
                    j += 1;
                    continue;
                }
                if c.is_digit(radix) {
                    digits.push(c);
                    j += 1;
                } else {
                    break;
                }
            }
            if digits.is_empty() {
                return None;
            }
            let value = u64::from_str_radix(&digits, radix).ok()?;
            return Some((value as f64, j));
        }
    }

    let mut buffer = String::new();
    let mut has_digit = false;
    let mut seen_dot = false;
    let mut seen_exp = false;
    while i < len {
        let c = chars[i];
        if c.is_ascii_digit() {
            buffer.push(c);
            has_digit = true;
            i += 1;
            continue;
        }
        if c == '_' {
            i += 1;
            continue;
        }
        if c == '.' && !seen_dot && !seen_exp {
            seen_dot = true;
            buffer.push('.');
            i += 1;
            continue;
        }
        if comma_decimal && c == ',' && !seen_dot && !seen_exp {
            if chars.get(i + 1).is_some_and(|n| n.is_ascii_digit()) {
                seen_dot = true;
                buffer.push('.');
                i += 1;
                continue;
            }
            break;
        }
        if (c == 'e' || c == 'E') && !seen_exp && has_digit {
            let mut next = i + 1;
            let mut sign: Option<char> = None;
            if let Some(&candidate) = chars.get(next)
                && (candidate == '+' || candidate == '-')
            {
                sign = Some(candidate);
                next += 1;
            }
            if chars.get(next).is_some_and(|n| n.is_ascii_digit()) {
                buffer.push('e');
                if let Some(s) = sign {
                    buffer.push(s);
                }
                seen_exp = true;
                i = next;
                continue;
            }
            break;
        }
        break;
    }

    if !has_digit {
        return None;
    }
    let value: f64 = buffer.parse().ok()?;
    if !value.is_finite() {
        return None;
    }
    Some((value, i))
}

fn tokenize(input: &str, comma_decimal: bool) -> Option<Vec<Tok>> {
    let chars: Vec<char> = input.chars().collect();
    let mut tokens: Vec<Tok> = Vec::new();
    let mut i = 0usize;

    while i < chars.len() {
        if tokens.len() > MAX_TOKENS {
            return None;
        }
        let c = chars[i];
        if c.is_whitespace() {
            i += 1;
            continue;
        }
        let starts_decimal = (c == '.' || (comma_decimal && c == ','))
            && chars.get(i + 1).is_some_and(|n| n.is_ascii_digit());
        if c.is_ascii_digit() || starts_decimal {
            let (value, next) = scan_number(&chars, i, comma_decimal)?;
            tokens.push(Tok::Num(value));
            i = next;
            continue;
        }
        if c.is_alphabetic() {
            let start = i;
            while i < chars.len() && chars[i].is_alphanumeric() {
                i += 1;
            }
            let word: String = chars[start..i].iter().collect::<String>().to_lowercase();
            tokens.push(Tok::Word(Kw::lookup(&word)?));
            continue;
        }

        let next = chars.get(i + 1).copied();
        let token = match c {
            '+' => Tok::Plus,
            '-' => Tok::Minus,
            '*' => {
                if next == Some('*') {
                    i += 1;
                    Tok::Pow
                } else {
                    Tok::Star
                }
            }
            '/' => Tok::Slash,
            '^' => Tok::Caret,
            '%' => Tok::Percent,
            '(' => Tok::LParen,
            ')' => Tok::RParen,
            ',' => Tok::Comma,
            '<' if next == Some('<') => {
                i += 1;
                Tok::Shl
            }
            '>' if next == Some('>') => {
                i += 1;
                Tok::Shr
            }
            _ => return None,
        };
        i += 1;
        tokens.push(token);
    }

    Some(tokens)
}

struct Parser<'a> {
    tokens: &'a [Tok],
    pos: usize,
    depth: usize,
}

impl<'a> Parser<'a> {
    fn parse(tokens: &'a [Tok]) -> Option<Val> {
        let mut parser = Self {
            tokens,
            pos: 0,
            depth: 0,
        };
        let value = parser.shift()?;
        if parser.pos != tokens.len() {
            return None;
        }
        Some(value)
    }

    fn peek(&self) -> Option<Tok> {
        self.tokens.get(self.pos).copied()
    }

    fn peek_at(&self, offset: usize) -> Option<Tok> {
        self.tokens.get(self.pos + offset).copied()
    }

    fn bump(&mut self) -> Option<Tok> {
        let token = self.peek()?;
        self.pos += 1;
        Some(token)
    }

    fn enter(&mut self) -> Option<()> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            self.depth -= 1;
            return None;
        }
        Some(())
    }

    fn leave(&mut self) {
        self.depth = self.depth.saturating_sub(1);
    }

    fn shift(&mut self) -> Option<Val> {
        let mut left = self.additive()?;
        loop {
            let shift_left = match self.peek() {
                Some(Tok::Shl) => true,
                Some(Tok::Shr) => false,
                _ => break,
            };
            self.bump();
            let right = self.additive()?;
            let lhs = to_integer(left)?;
            let rhs = to_integer(right)?;
            if !(0..64).contains(&rhs) {
                return None;
            }
            let bits = rhs as u32;
            let result = if shift_left {
                let shifted = lhs.checked_shl(bits)?;
                // `i64::checked_shl` não detecta overflow aritmético: garante reversibilidade e sinal.
                if (shifted >> bits) != lhs || (lhs >= 0 && shifted < 0) {
                    return None;
                }
                shifted
            } else {
                lhs.checked_shr(bits)?
            };
            left = Val::Num(result as f64);
        }
        Some(left)
    }

    fn additive(&mut self) -> Option<Val> {
        let mut left = self.term()?;
        loop {
            let subtract = match self.peek() {
                Some(Tok::Plus) => false,
                Some(Tok::Minus) => true,
                _ => break,
            };
            self.bump();
            let right = self.term()?;
            left = match (left, right) {
                (Val::Pct(a), Val::Pct(b)) => Val::Pct(if subtract { a - b } else { a + b }),
                (Val::Num(base), Val::Pct(percent)) => {
                    let delta = base * percent / 100.0;
                    Val::Num(if subtract { base - delta } else { base + delta })
                }
                (lhs, Val::Num(value)) => Val::Num(if subtract {
                    lhs.num() - value
                } else {
                    lhs.num() + value
                }),
            };
            if !left.num().is_finite() {
                return None;
            }
        }
        Some(left)
    }

    fn term(&mut self) -> Option<Val> {
        let mut left = self.unary()?;
        loop {
            let multiply = match self.peek() {
                Some(Tok::Star) => Some(false),
                Some(Tok::Slash) => Some(true),
                Some(Tok::Percent) if self.percent_is_modulo() => Some(false),
                // `de` / `of` só multiplica quando o operando esquerdo é porcentagem (`25% de 800`),
                // evitando falsos positivos como `"2 de 10"`.
                Some(Tok::Word(Kw::De | Kw::Of)) if matches!(left, Val::Pct(_)) => Some(false),
                _ => None,
            };
            let Some(divide) = multiply else { break };
            let is_modulo = matches!(self.peek(), Some(Tok::Percent));
            self.bump();
            let right = self.unary()?;
            let rhs = right.num();
            if (divide || is_modulo) && rhs == 0.0 {
                return None;
            }
            let value = if is_modulo {
                left.num() % rhs
            } else if divide {
                left.num() / rhs
            } else {
                left.num() * rhs
            };
            if !value.is_finite() {
                return None;
            }
            left = Val::Num(value);
        }
        Some(left)
    }

    fn percent_is_modulo(&self) -> bool {
        matches!(self.peek(), Some(Tok::Percent)) && starts_operand(self.peek_at(1))
    }

    fn unary(&mut self) -> Option<Val> {
        self.enter()?;
        let value = match self.peek() {
            Some(Tok::Plus) => {
                self.bump();
                self.unary()
            }
            Some(Tok::Minus) => {
                self.bump();
                self.unary().map(|v| Val::Num(-v.num()))
            }
            _ => self.power(),
        };
        self.leave();
        value
    }

    fn power(&mut self) -> Option<Val> {
        let base = self.postfix()?;
        if !matches!(self.peek(), Some(Tok::Caret | Tok::Pow)) {
            return Some(base);
        }
        self.bump();
        self.enter()?;
        let exponent = self.unary();
        self.leave();
        let exponent = exponent?;
        let value = base.num().powf(exponent.num());
        if !value.is_finite() {
            return None;
        }
        Some(Val::Num(value))
    }

    fn postfix(&mut self) -> Option<Val> {
        let value = self.primary()?;
        if matches!(self.peek(), Some(Tok::Percent)) && !starts_operand(self.peek_at(1)) {
            self.bump();
            return Some(Val::Pct(value.num()));
        }
        Some(value)
    }

    fn primary(&mut self) -> Option<Val> {
        match self.peek()? {
            Tok::Num(value) => {
                self.bump();
                Some(Val::Num(value))
            }
            Tok::LParen => {
                self.bump();
                self.enter()?;
                let inner = self.shift();
                self.leave();
                let inner = inner?;
                match self.bump()? {
                    Tok::RParen => Some(inner),
                    _ => None,
                }
            }
            Tok::Word(kw) => self.word(kw),
            _ => None,
        }
    }

    fn word(&mut self, kw: Kw) -> Option<Val> {
        match kw {
            Kw::Pi => {
                self.bump();
                Some(Val::Num(consts::PI))
            }
            Kw::E => {
                self.bump();
                Some(Val::Num(consts::E))
            }
            _ if kw.is_function() => {
                self.bump();
                if !matches!(self.bump()?, Tok::LParen) {
                    return None;
                }
                self.enter()?;
                let mut args = vec![self.shift()?];
                while matches!(self.peek(), Some(Tok::Comma)) {
                    self.bump();
                    args.push(self.shift()?);
                }
                self.leave();
                if !matches!(self.bump()?, Tok::RParen) {
                    return None;
                }
                apply_function(kw, &args)
            }
            _ => None,
        }
    }
}

fn to_integer(value: Val) -> Option<i64> {
    let number = value.num();
    if !number.is_finite() || number.fract() != 0.0 || number.abs() > 9.0e18 {
        return None;
    }
    Some(number as i64)
}

fn apply_function(kw: Kw, args: &[Val]) -> Option<Val> {
    let unary = || -> Option<f64> {
        if args.len() != 1 {
            return None;
        }
        Some(args[0].num())
    };
    let value = match kw {
        Kw::Sqrt => {
            let x = unary()?;
            if x < 0.0 {
                return None;
            }
            x.sqrt()
        }
        Kw::Abs => unary()?.abs(),
        Kw::Round => unary()?.round(),
        Kw::Floor => unary()?.floor(),
        Kw::Ceil => unary()?.ceil(),
        Kw::Ln => {
            let x = unary()?;
            if x <= 0.0 {
                return None;
            }
            x.ln()
        }
        Kw::Log10 => {
            let x = unary()?;
            if x <= 0.0 {
                return None;
            }
            x.log10()
        }
        Kw::Log2 => {
            let x = unary()?;
            if x <= 0.0 {
                return None;
            }
            x.log2()
        }
        Kw::Sin => unary()?.sin(),
        Kw::Cos => unary()?.cos(),
        Kw::Tan => unary()?.tan(),
        Kw::Min => {
            if args.len() < 2 {
                return None;
            }
            let mut best = args[0].num();
            for arg in args.iter().skip(1) {
                best = best.min(arg.num());
            }
            best
        }
        Kw::Max => {
            if args.len() < 2 {
                return None;
            }
            let mut best = args[0].num();
            for arg in args.iter().skip(1) {
                best = best.max(arg.num());
            }
            best
        }
        _ => return None,
    };
    if !value.is_finite() {
        return None;
    }
    Some(Val::Num(value))
}

fn arithmetic(text: &str) -> Option<CalcResult> {
    // Tenta primeiro vírgula como separador de argumentos (`min(5,2)`), depois como decimal PT-BR (`3,5 * 2`, `sqrt(2,25)`).
    for comma_decimal in [false, true] {
        let Some(tokens) = tokenize(text, comma_decimal) else {
            continue;
        };
        if tokens.is_empty() {
            continue;
        }
        if let Some(value) = Parser::parse(&tokens) {
            let number = value.num();
            if number.is_finite() {
                return Some(CalcResult::plain(format_number(number)));
            }
        }
    }
    None
}

// --- Formatação -------------------------------------------------------------------

/// Arredonda para `digits` algarismos significativos, removendo ruído de ponto flutuante.
fn round_significant(value: f64, digits: i32) -> f64 {
    if value == 0.0 || !value.is_finite() {
        return value;
    }
    let magnitude = value.abs().log10().floor();
    let exponent = f64::from(digits) - 1.0 - magnitude;
    if !(-300.0..=300.0).contains(&exponent) {
        return value;
    }
    let factor = 10f64.powf(exponent);
    let scaled = value * factor;
    if !scaled.is_finite() || scaled.abs() > 1.0e300 {
        return value;
    }
    scaled.round() / factor
}

/// Formata sem `.0` desnecessário e sem zeros finais inúteis (`0.1 + 0.2` -> `0.3`),
/// preservando inteiros exatos até 2^53 sem truncar para 12 dígitos.
fn format_number(value: f64) -> String {
    if !value.is_finite() {
        return "indefinido".to_string();
    }
    if value == 0.0 {
        return "0".to_string();
    }
    if value.fract() == 0.0 && value.abs() < 9_007_199_254_740_992.0 {
        return format!("{}", value as i64);
    }
    let rounded = round_significant(value, 12);
    if rounded == 0.0 {
        return "0".to_string();
    }
    if rounded.fract() == 0.0 && rounded.abs() < 9_007_199_254_740_992.0 {
        return format!("{}", rounded as i64);
    }
    format!("{rounded}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn result_of(expr: &str) -> String {
        evaluate(expr)
            .unwrap_or_else(|| panic!("esperava resultado para {expr:?}"))
            .display
    }

    fn run(query: &str) -> Vec<SearchItem> {
        let q = ParsedQuery::parse(query);
        let mut out = Vec::new();
        CalcProvider::new().search(&q, &CancelToken::never(), &mut out);
        out
    }

    #[test]
    fn provider_name_is_stable() {
        assert_eq!(CalcProvider::new().name(), "calc");
    }

    #[test]
    fn arithmetic_respects_precedence() {
        assert_eq!(result_of("1920/16*9"), "1080");
        assert_eq!(result_of("2 + 3 * 4"), "14");
        assert_eq!(result_of("(2 + 3) * 4"), "20");
        assert_eq!(result_of("-3 + 10"), "7");
    }

    #[test]
    fn float_noise_is_rounded_away() {
        assert_eq!(result_of("0.1 + 0.2"), "0.3");
        assert_eq!(result_of("1.1 * 3"), "3.3");
        assert_eq!(result_of("10 / 4"), "2.5");
    }

    #[test]
    fn comma_works_as_decimal_separator() {
        assert_eq!(result_of("3,5 * 2"), "7");
        assert_eq!(result_of("1,5 + 2,5"), "4");
    }

    #[test]
    fn power_is_right_associative() {
        assert_eq!(result_of("2^3^2"), "512");
        assert_eq!(result_of("2**10"), "1024");
    }

    #[test]
    fn numeric_literals_in_every_base() {
        // Digitar 0xFF/0b1010/0o777 mostra o decimal como resultado principal e as bases no detalhe.
        let hex = evaluate("0xFF").unwrap();
        assert_eq!(hex.display, "255");
        assert_eq!(hex.detail.as_deref(), Some("0xFF · 0b11111111"));
        let bin = evaluate("0b1010").unwrap();
        assert_eq!(bin.display, "10");
        assert_eq!(bin.detail.as_deref(), Some("0b1010 · 0xA"));
        assert_eq!(result_of("0o777"), "511");
    }

    #[test]
    fn base_conversions() {
        assert_eq!(result_of("255 em hex"), "0xFF");
        assert_eq!(result_of("10 em bin"), "0b1010");
        assert_eq!(result_of("0o17 em dec"), "15");
        assert_eq!(result_of("4096 to hex"), "0x1000");
    }

    #[test]
    fn percentages_of_a_base() {
        assert_eq!(result_of("25% de 800"), "200");
        assert_eq!(result_of("800 + 15%"), "920");
        assert_eq!(result_of("800 - 20%"), "640");
    }

    #[test]
    fn math_functions() {
        assert_eq!(result_of("sqrt(144)"), "12");
        assert_eq!(result_of("min(5, 2, 9)"), "2");
        assert_eq!(result_of("max(5, 2, 9)"), "9");
        assert_eq!(result_of("round(2.6)"), "3");
    }

    #[test]
    fn unit_conversions() {
        assert_eq!(result_of("2 gb em mb"), "2048");
        assert_eq!(result_of("32 f em c"), "0");
        assert_eq!(result_of("212 f em c"), "100");
        assert_eq!(result_of("1 h em min"), "60");
    }

    #[test]
    fn division_and_modulo_by_zero_yield_none() {
        assert!(evaluate("1/0").is_none());
        assert!(evaluate("5/0").is_none());
        assert!(evaluate("1 % 0").is_none());
        assert!(run("=1/0").is_empty());
    }

    #[test]
    fn malformed_input_never_panics() {
        for expr in ["", "   ", "+++", "(((", ")*(", "2 +", "sqrt(", "1e", "0x"] {
            assert!(evaluate(expr).is_none(), "expressão inválida: {expr:?}");
        }
        assert!(evaluate(&"9".repeat(MAX_INPUT_LEN + 1)).is_none());
    }

    #[test]
    fn moderate_nesting_still_evaluates() {
        let expr = format!("{}1{}", "(".repeat(20), ")".repeat(20));
        assert_eq!(result_of(&expr), "1");
    }

    #[test]
    fn deep_nesting_hits_the_limit_without_panicking() {
        let expr = format!("{}1{}", "(".repeat(200), ")".repeat(200));
        assert!(expr.len() < MAX_INPUT_LEN);
        assert!(evaluate(&expr).is_none());
    }

    #[test]
    fn unified_mode_ignores_plain_text() {
        assert!(run("2026").is_empty(), "ano não é conta");
        assert!(run("win32").is_empty(), "nome com dígitos não é conta");
        assert!(run("relatorio-2026.pdf").is_empty());
    }

    #[test]
    fn unified_mode_accepts_obvious_math() {
        let out = run("0.1 + 0.2");
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].title, "0.3");
        assert_eq!(out[0].kind, ItemKind::Calculator);
        assert!(matches!(out[0].action, Action::CopyText(_)));
    }

    #[test]
    fn calculator_mode_forces_evaluation() {
        let out = run("=42");
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].title, "42");
        assert_eq!(out[0].id, RESULT_ID);
    }

    #[test]
    fn other_modes_stay_silent() {
        for query in [">1+1", ":1+1", "/1+1"] {
            assert!(run(query).is_empty(), "modo não é calculadora: {query}");
        }
    }

    #[test]
    fn cancellation_prevents_emission() {
        let source = winfind_core::CancelSource::new();
        let token = source.next_token();
        source.cancel_all();
        let mut out = Vec::new();
        CalcProvider::new().search(&ParsedQuery::parse("=1+1"), &token, &mut out);
        assert!(out.is_empty());
    }

    #[test]
    fn multi_arg_without_space_and_arity_validation() {
        assert_eq!(result_of("min(5,2)"), "2");
        assert_eq!(result_of("min(1,2,3)"), "1");
        assert_eq!(result_of("sqrt(2,25)"), "1.5");
        assert_eq!(result_of(",5 + 1"), "1.5");
        assert!(evaluate("round(3.14159, 2)").is_none());
        assert!(evaluate("min(5)").is_none());
    }

    #[test]
    fn shift_overflow_and_large_integers_are_exact() {
        assert!(evaluate("1 << 63").is_none());
        assert!(evaluate("2 << 63").is_none());
        assert_eq!(result_of("1 << 10"), "1024");
        assert_eq!(result_of("1000000000000 + 1"), "1000000000001");
        assert!(evaluate("1 / 1e999").is_none());
    }

    #[test]
    fn hex_over_53_bits_and_negative_base_conversion_preserve_precision_and_sign() {
        let big = evaluate("0x123456789ABCDEF1").expect("hex 64 bits");
        assert_eq!(big.display, "1311768467463790321");
        assert!(
            big.detail
                .as_deref()
                .unwrap()
                .contains("0x123456789ABCDEF1")
        );

        let neg_hex = evaluate("-0xFF").expect("-0xFF");
        assert_eq!(neg_hex.display, "-255");
        assert!(neg_hex.detail.as_deref().unwrap().contains("-0xFF"));

        let neg_conv = evaluate("-10 em hex").expect("-10 em hex");
        assert_eq!(neg_conv.display, "-0xA");
        assert_eq!(neg_conv.detail.as_deref(), Some("-0xA (-0b1010)"));
    }

    #[test]
    fn percentages_and_unified_consistency() {
        assert_eq!(result_of("10% + 20%"), "0.3");
        assert!(
            run("2 de 10").is_empty(),
            "2 de 10 não é conta de porcentagem"
        );
        assert_eq!(run("25% de 800")[0].title, "200");
        assert_eq!(run("2gb em mb")[0].title, "2048");
        assert_eq!(run("10 quilômetros em metros")[0].title, "10000");
        assert_eq!(run("10 em BINÁRIO")[0].title, "0b1010");
        assert_eq!(run("2 gb in mb")[0].title, "2048");
        assert!(!run("sin(pi)").is_empty());
    }
}
