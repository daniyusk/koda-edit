//! Papéis sintáticos canônicos ([`SyntaxRole`]), spans efêmeros de viewport
//! ([`HighlightSpan`]) e resolução determinística de capturas sobrepostas.
//!
//! Cada variante de [`SyntaxRole`] possui um discriminante `u16` estável que
//! mapeia 1:1 para `ThemeRole::Syntax(u16)` no `koda-core`, mantendo zero
//! acoplamento reverso entre `koda-syntax` e `koda-core`.

use core::ops::Range;

/// Papel semântico de destaque sintático mapeado 1:1 para `ThemeRole::Syntax(u16)`.
#[repr(u16)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SyntaxRole {
    /// Texto sem destaque sintático específico.
    #[default]
    Plain = 0,
    /// Comentários comuns (`@comment`).
    Comment = 1,
    /// Comentários de documentação (`@comment.documentation`).
    CommentDoc = 2,
    /// Palavras-chave da linguagem (`@keyword`, `@keyword.*`).
    Keyword = 3,
    /// Literais de string e caractere (`@string`).
    String = 4,
    /// Sequências de escape dentro de strings (`@escape`, `@string.escape`).
    StringEscape = 5,
    /// Literais numéricos inteiros e flutuantes (`@number`).
    Number = 6,
    /// Literais booleanos (`@boolean`).
    Boolean = 7,
    /// Constantes definidas pelo usuário (`@constant`).
    Constant = 8,
    /// Constantes embutidas da linguagem (`@constant.builtin`).
    ConstantBuiltin = 9,
    /// Tipos, structs, traits, enums e módulos (`@type`, `@module`, `@namespace`).
    Type = 10,
    /// Tipos primitivos embutidos (`@type.builtin`).
    TypeBuiltin = 11,
    /// Funções livres e declarações de função (`@function`).
    Function = 12,
    /// Chamadas de método (`@function.method`, `@method`).
    FunctionMethod = 13,
    /// Invocações de macro (`@function.macro`, `@macro`).
    FunctionMacro = 14,
    /// Variáveis genéricas (`@variable`).
    Variable = 15,
    /// Variáveis especiais da linguagem (`self`, `this`, `@variable.builtin`).
    VariableBuiltin = 16,
    /// Parâmetros de função (`@variable.parameter`, `@parameter`).
    VariableParameter = 17,
    /// Campos de struct e chaves de objetos/tabelas (`@property`, `@field`, `@string.special.key`).
    Property = 18,
    /// Construtores de variantes/enums (`@constructor`).
    Constructor = 19,
    /// Operadores (`@operator`).
    Operator = 20,
    /// Delimitadores de agrupamento `()`, `[]`, `{}`, `<>` (`@punctuation.bracket`).
    PunctuationBracket = 21,
    /// Delimitadores separadores `,`, `;`, `:`, `.`, `::` (`@punctuation.delimiter`).
    PunctuationDelimiter = 22,
    /// Atributos e decoradores (`@attribute`).
    Attribute = 23,
    /// Rótulos e lifetimes (`@label`, `@lifetime`).
    Label = 24,
    /// Tags de marcação ou blocos especiais (`@tag`, `@embedded`, `@string.special`).
    Tag = 25,
    /// Títulos de documentos (`@markup.heading`).
    Heading = 26,
    /// Texto forte (`@markup.strong`).
    Strong = 27,
    /// Texto enfatizado (`@markup.italic`).
    Emphasis = 28,
    /// Endereços e textos de links (`@markup.link`).
    Link = 29,
}

impl SyntaxRole {
    /// Quantidade total de papéis sintáticos canônicos.
    pub const COUNT: usize = 30;

    /// Retorna o índice numérico `u16` estável para `ThemeRole::Syntax(u16)`.
    #[inline]
    pub const fn as_u16(self) -> u16 {
        self as u16
    }

    /// Resolve o nome de uma captura Tree-sitter (sem `@`) para [`SyntaxRole`],
    /// aplicando fallback hierárquico pelo prefixo anterior ao primeiro `.`.
    pub fn from_capture_name(name: &str) -> Option<Self> {
        let trimmed = name.strip_prefix('@').unwrap_or(name);
        if let Some(exact) = match_exact_capture(trimmed) {
            return Some(exact);
        }
        let prefix = trimmed.split('.').next()?;
        match_exact_capture(prefix)
    }
}

#[inline]
fn match_exact_capture(name: &str) -> Option<SyntaxRole> {
    Some(match name {
        "comment" => SyntaxRole::Comment,
        "comment.documentation" | "comment.doc" => SyntaxRole::CommentDoc,
        "keyword" => SyntaxRole::Keyword,
        "string" => SyntaxRole::String,
        "string.special.key" => SyntaxRole::Property,
        "string.special" | "string.special.symbol" => SyntaxRole::Tag,
        "escape" | "string.escape" => SyntaxRole::StringEscape,
        "number" | "float" | "integer" => SyntaxRole::Number,
        "boolean" => SyntaxRole::Boolean,
        "constant" => SyntaxRole::Constant,
        "constant.builtin" => SyntaxRole::ConstantBuiltin,
        "type" | "module" | "namespace" => SyntaxRole::Type,
        "type.builtin" => SyntaxRole::TypeBuiltin,
        "function" => SyntaxRole::Function,
        "function.method" | "method" => SyntaxRole::FunctionMethod,
        "function.macro" | "macro" => SyntaxRole::FunctionMacro,
        "variable" => SyntaxRole::Variable,
        "variable.builtin" => SyntaxRole::VariableBuiltin,
        "variable.parameter" | "parameter" => SyntaxRole::VariableParameter,
        "property" | "field" => SyntaxRole::Property,
        "constructor" => SyntaxRole::Constructor,
        "operator" => SyntaxRole::Operator,
        "punctuation.bracket" => SyntaxRole::PunctuationBracket,
        "punctuation" | "punctuation.delimiter" | "punctuation.special" => {
            SyntaxRole::PunctuationDelimiter
        }
        "attribute" => SyntaxRole::Attribute,
        "label" | "lifetime" => SyntaxRole::Label,
        "tag" | "embedded" => SyntaxRole::Tag,
        "none" => SyntaxRole::Plain,
        "markup.heading" => SyntaxRole::Heading,
        "markup.strong" => SyntaxRole::Strong,
        "markup.italic" => SyntaxRole::Emphasis,
        "markup.link" => SyntaxRole::Link,
        "markup.link.label" | "markup.raw" => SyntaxRole::String,
        "markup.quote" => SyntaxRole::CommentDoc,
        _ => return None,
    })
}

/// Span efêmero de destaque sintático restrito ao `Viewport2D`.
///
/// Armazenado em um `Vec<HighlightSpan>` reutilizado por frame (~15 KiB em regime
/// estacionário), nunca persistido na `MarkTree` (Invariante 1 da Fase 3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct HighlightSpan {
    /// Início canônico em bytes UTF-8 no documento.
    pub start_byte: usize,
    /// Fim exclusivo em bytes UTF-8 no documento.
    pub end_byte: usize,
    /// Papel sintático resolvido (mapeia 1:1 para `ThemeRole::Syntax(role_id)`).
    pub role_id: u16,
}

impl HighlightSpan {
    /// Cria um novo [`HighlightSpan`] a partir de um [`SyntaxRole`].
    #[inline]
    pub const fn new(start_byte: usize, end_byte: usize, role: SyntaxRole) -> Self {
        Self {
            start_byte,
            end_byte,
            role_id: role.as_u16(),
        }
    }

    /// Retorna o intervalo em bytes `[start_byte, end_byte)`.
    #[inline]
    pub const fn byte_range(self) -> Range<usize> {
        self.start_byte..self.end_byte
    }

    /// Comprimento do span em bytes.
    #[inline]
    pub const fn len(self) -> usize {
        self.end_byte.saturating_sub(self.start_byte)
    }

    /// Indica se o span é vazio.
    #[inline]
    pub const fn is_empty(self) -> bool {
        self.start_byte >= self.end_byte
    }
}

/// Captura bruta coletada antes da resolução de sobreposições no viewport.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RawCapture {
    /// Início já recortado ao viewport.
    pub start: usize,
    /// Fim já recortado ao viewport.
    pub end: usize,
    /// Comprimento original do nó na CST (menor = mais específico / interno).
    pub original_len: usize,
    /// Índice do padrão na `Query` (maior vence em intervalos de mesmo comprimento).
    pub pattern_index: u32,
    /// Ordem sequencial de captura (desempate determinístico).
    pub order: u32,
    /// Papel sintático associado à captura.
    pub role_id: u16,
}

impl RawCapture {
    /// Retorna `true` se `self` tem precedência sobre `other`:
    /// 1. Nó mais específico (menor `original_len`) vence o nó envolvente.
    /// 2. Para o mesmo comprimento, padrão posterior na query (`pattern_index`) vence.
    /// 3. Desempate determinístico por ordem de captura (`order`).
    #[inline]
    fn beats(&self, other: &Self) -> bool {
        if self.original_len != other.original_len {
            return self.original_len < other.original_len;
        }
        if self.pattern_index != other.pattern_index {
            return self.pattern_index > other.pattern_index;
        }
        self.order > other.order
    }
}

/// Converte capturas potencialmente sobrepostas/aninhadas em `HighlightSpan`s
/// estritamente ordenados, disjuntos e coalescidos, recortados ao viewport.
///
/// Reutiliza `active_scratch` e `out` para manter zero alocações em regime
/// estacionário. Complexidade `O(K log K + K * D)` onde `K` é o número de
/// capturas no viewport (~200–400) e `D` a profundidade de aninhamento (~2–5).
pub(crate) fn resolve_overlapping_captures(
    raw: &mut [RawCapture],
    active_scratch: &mut Vec<RawCapture>,
    out: &mut Vec<HighlightSpan>,
) {
    out.clear();
    active_scratch.clear();
    if raw.is_empty() {
        return;
    }

    raw.sort_unstable_by_key(|c| (c.start, c.end, c.pattern_index, c.order));

    let mut idx = 0usize;
    let mut cur_pos = raw[0].start;

    while idx < raw.len() || !active_scratch.is_empty() {
        // 1. Insere todas as capturas que começam exatamente em `cur_pos`.
        while idx < raw.len() && raw[idx].start == cur_pos {
            let cap = raw[idx];
            if cap.start < cap.end {
                active_scratch.push(cap);
            }
            idx += 1;
        }

        // 2. Se não há nada ativo, salta direto para o início da próxima captura.
        if active_scratch.is_empty() {
            if idx < raw.len() {
                cur_pos = raw[idx].start;
                continue;
            }
            break;
        }

        // 3. Próxima fronteira: menor fim ativo ou início da próxima captura.
        let mut next_pos = usize::MAX;
        for cap in active_scratch.iter() {
            if cap.end < next_pos {
                next_pos = cap.end;
            }
        }
        if idx < raw.len() && raw[idx].start < next_pos {
            next_pos = raw[idx].start;
        }

        // 4. Emite o segmento `[cur_pos, next_pos)` com a captura ativa vencedora.
        if cur_pos < next_pos {
            let mut best = active_scratch[0];
            for &cand in &active_scratch[1..] {
                if cand.beats(&best) {
                    best = cand;
                }
            }
            push_coalesced(out, cur_pos, next_pos, best.role_id);
        }

        // 5. Avança `cur_pos` e descarta capturas encerradas.
        cur_pos = next_pos;
        active_scratch.retain(|cap| cap.end > cur_pos);
    }
}

#[inline]
fn push_coalesced(out: &mut Vec<HighlightSpan>, start: usize, end: usize, role_id: u16) {
    if let Some(last) = out.last_mut()
        && last.end_byte == start
        && last.role_id == role_id
    {
        last.end_byte = end;
        return;
    }
    out.push(HighlightSpan {
        start_byte: start,
        end_byte: end,
        role_id,
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_exact_and_hierarchical_capture_names() {
        assert_eq!(
            SyntaxRole::from_capture_name("keyword"),
            Some(SyntaxRole::Keyword)
        );
        assert_eq!(
            SyntaxRole::from_capture_name("keyword.control.conditional"),
            Some(SyntaxRole::Keyword)
        );
        assert_eq!(
            SyntaxRole::from_capture_name("@comment.documentation"),
            Some(SyntaxRole::CommentDoc)
        );
        assert_eq!(
            SyntaxRole::from_capture_name("string.special.key"),
            Some(SyntaxRole::Property)
        );
        assert_eq!(
            SyntaxRole::from_capture_name("function.macro"),
            Some(SyntaxRole::FunctionMacro)
        );
        assert_eq!(SyntaxRole::from_capture_name("unknown_capture"), None);
    }

    #[test]
    fn resolves_nested_and_equal_range_overlaps_deterministically() {
        let mut raw = vec![
            // String externa [0..12] com escape interno [4..6].
            RawCapture {
                start: 0,
                end: 12,
                original_len: 12,
                pattern_index: 10,
                order: 0,
                role_id: SyntaxRole::String.as_u16(),
            },
            RawCapture {
                start: 4,
                end: 6,
                original_len: 2,
                pattern_index: 15,
                order: 1,
                role_id: SyntaxRole::StringEscape.as_u16(),
            },
            // Mesmo intervalo [20..30]: pattern_index 73 (CommentDoc) vence 70 (Comment).
            RawCapture {
                start: 20,
                end: 30,
                original_len: 10,
                pattern_index: 70,
                order: 2,
                role_id: SyntaxRole::Comment.as_u16(),
            },
            RawCapture {
                start: 20,
                end: 30,
                original_len: 10,
                pattern_index: 73,
                order: 3,
                role_id: SyntaxRole::CommentDoc.as_u16(),
            },
        ];

        let mut active = Vec::new();
        let mut out = Vec::new();
        resolve_overlapping_captures(&mut raw, &mut active, &mut out);

        assert_eq!(
            out,
            vec![
                HighlightSpan::new(0, 4, SyntaxRole::String),
                HighlightSpan::new(4, 6, SyntaxRole::StringEscape),
                HighlightSpan::new(6, 12, SyntaxRole::String),
                HighlightSpan::new(20, 30, SyntaxRole::CommentDoc),
            ]
        );
    }
}
