//! Gerenciamento *lazy* de fontes do sistema e fallback automático via `fontique`.
//!
//! - Não escaneia nem mapeia (`mmap`) todas as fontes do disco no startup: utiliza
//!   `fontique::Collection` + `SourceCache` para abrir apenas os arquivos efetivamente
//!   consultados.
//! - Compartilha os bytes das fontes em zero-copy entre `fontique`, `harfrust` e `skrifa`.
//! - Resolve fallback por script/idioma respeitando *variation selectors* (`U+FE0F` para
//!   apresentação emoji colorida e `U+FE0E` para apresentação textual monocromática).

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use fontique::{
    Attributes, Blob, Collection, CollectionOptions, FallbackKey, FontStyle, FontWeight,
    GenericFamily, Language, QueryFamily, QueryStatus, Script, SourceCache, SourceCacheOptions,
};
use koda_core::StyleAttrs;
use skrifa::raw::TableProvider;
use skrifa::{FontRef as SkrifaFontRef, MetadataProvider};

/// Seletor de variação Unicode para apresentação Emoji (colorida).
pub const VS_EMOJI: char = '\u{FE0F}';

/// Seletor de variação Unicode para apresentação Textual (monocromática).
pub const VS_TEXT: char = '\u{FE0E}';

/// Capacidade máxima do cache LRU de resolução de fallback por codepoint.
const FALLBACK_CACHE_CAPACITY: usize = 4096;

/// Identificador compacto de uma face de fonte carregada no [`FontManager`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FontId(pub u16);

/// Famílias proporcionais do chrome, em ordem de preferência. Só faces estáticas: as
/// variáveis (`Segoe UI Variable`) renderizariam sempre no peso padrão.
const UI_FAMILIES: [&str; 1] = ["Segoe UI"];

/// Corpo da fonte de interface em relação ao da fonte de código (`13 px` para `14 px`).
const UI_SIZE_RATIO: f32 = 13.0 / 14.0;

/// Chave de estilo tipográfico (negrito / itálico / interface) derivada de [`StyleAttrs`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FontStyleKey {
    /// Peso negrito (`FontWeight::BOLD`; seminegrito na fonte de interface).
    pub bold: bool,
    /// Inclinação itálica (`FontStyle::Italic`).
    pub italic: bool,
    /// Fonte proporcional de interface; `false` usa a monoespaçada do código.
    pub ui: bool,
}

impl FontStyleKey {
    /// Rótulos do chrome (menus, abas, painéis, barra de status).
    pub const UI: Self = Self {
        bold: false,
        italic: false,
        ui: true,
    };

    /// Títulos e ênfases do chrome.
    pub const UI_BOLD: Self = Self {
        bold: true,
        italic: false,
        ui: true,
    };

    /// Fonte de código com peso `bold`.
    #[inline]
    #[must_use]
    pub const fn code(bold: bool) -> Self {
        Self {
            bold,
            italic: false,
            ui: false,
        }
    }

    /// Fonte de interface com peso `bold`.
    #[inline]
    #[must_use]
    pub const fn ui(bold: bool) -> Self {
        Self {
            bold,
            italic: false,
            ui: true,
        }
    }

    /// Constrói uma chave de estilo a partir dos atributos semânticos do `koda-core`.
    #[inline]
    pub const fn from_style_attrs(attrs: StyleAttrs) -> Self {
        Self {
            bold: attrs.contains(StyleAttrs::BOLD),
            italic: attrs.contains(StyleAttrs::ITALIC),
            ui: false,
        }
    }

    #[inline]
    fn to_fontique_attributes(self) -> Attributes {
        Attributes {
            weight: match (self.bold, self.ui) {
                (true, true) => FontWeight::SEMI_BOLD,
                (true, false) => FontWeight::BOLD,
                (false, _) => FontWeight::NORMAL,
            },
            style: if self.italic {
                FontStyle::Italic
            } else {
                FontStyle::Normal
            },
            ..Attributes::default()
        }
    }
}

/// Configuração tipográfica do editor.
#[derive(Debug, Clone, PartialEq)]
pub struct FontConfig {
    /// Lista ordenada de famílias preferenciais (fallback automático para `Monospace`).
    pub families: Vec<String>,
    /// Tamanho da fonte em pixels lógicos/físicos.
    pub font_size_px: f32,
    /// Quantidade de células por parada de tabulação.
    pub tab_size: u8,
    /// Código BCP-47 opcional de idioma para desambiguar fallback CJK/regional (ex.: `"pt-BR"`, `"ja"`).
    pub locale: Option<String>,
    /// Habilita consulta às fontes do sistema operacional via `fontique`.
    pub use_system_fonts: bool,
}

impl Default for FontConfig {
    fn default() -> Self {
        Self {
            families: vec![
                String::from("JetBrains Mono"),
                String::from("Cascadia Mono"),
                String::from("Cascadia Code"),
                String::from("Consolas"),
                String::from("SF Mono"),
                String::from("DejaVu Sans Mono"),
                String::from("Liberation Mono"),
            ],
            font_size_px: 14.0,
            tab_size: 4,
            locale: None,
            use_system_fonts: true,
        }
    }
}

/// Métricas verticais e horizontais escaladas para o tamanho de fonte configurado.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FontMetrics {
    /// Tamanho nominal em pixels.
    pub font_size_px: f32,
    /// Ascendente acima da baseline (pixels positivos).
    pub ascent: f32,
    /// Descendente abaixo da baseline (pixels positivos).
    pub descent: f32,
    /// Espaçamento extra entre linhas (leading).
    pub leading: f32,
    /// Altura total recomendada de linha (`ceil(ascent + descent + leading)`).
    pub line_height: f32,
    /// Largura nominal de uma célula ASCII (`' '` ou `'0'`).
    pub cell_width: f32,
    /// Posição vertical sugerida do sublinhado relativa à baseline (positiva = abaixo).
    pub underline_offset: f32,
    /// Espessura sugerida da linha de sublinhado/tachado.
    pub stroke_size: f32,
}

impl FontMetrics {
    /// Métricas determinísticas de fallback quando nenhuma fonte foi carregada.
    pub fn fallback(font_size_px: f32) -> Self {
        let size = font_size_px.max(4.0);
        let ascent = (size * 0.80).ceil();
        let descent = (size * 0.20).ceil();
        let leading = (size * 0.15).round();
        let line_height = (ascent + descent + leading).max(size);
        Self {
            font_size_px: size,
            ascent,
            descent,
            leading,
            line_height,
            cell_width: (size * 0.60).max(1.0),
            underline_offset: (descent * 0.5).max(1.0),
            stroke_size: (size / 14.0).clamp(1.0, 2.5),
        }
    }
}

/// Wrapper zero-copy para compartilhar `fontique::Blob<u8>` com `harfrust::font::Blob`.
#[derive(Clone)]
struct SharedFontBlob(Blob<u8>);

impl AsRef<[u8]> for SharedFontBlob {
    #[inline]
    fn as_ref(&self) -> &[u8] {
        self.0.data()
    }
}

/// Face de fonte carregada sob demanda.
pub(crate) struct LoadedFont {
    blob: Blob<u8>,
    face_index: u32,
    harfrust_font: harfrust::Font,
    has_color_tables: bool,
    units_per_em: u16,
    size_ratio: f32,
}

impl core::fmt::Debug for LoadedFont {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("LoadedFont")
            .field("blob_id", &self.blob.id())
            .field("face_index", &self.face_index)
            .field("has_color_tables", &self.has_color_tables)
            .field("units_per_em", &self.units_per_em)
            .finish()
    }
}

impl LoadedFont {
    fn from_blob(blob: Blob<u8>, face_index: u32, size_ratio: f32) -> Option<Self> {
        let skrifa_ref = SkrifaFontRef::from_index(blob.data(), face_index).ok()?;
        let has_color_tables =
            skrifa_ref.colr().is_ok() || skrifa_ref.cbdt().is_ok() || skrifa_ref.sbix().is_ok();
        let units_per_em = skrifa_ref
            .head()
            .map(|h| h.units_per_em())
            .unwrap_or(1000)
            .max(1);

        let shared: Arc<dyn AsRef<[u8]> + Send + Sync> = Arc::new(SharedFontBlob(blob.clone()));
        let hr_blob = harfrust::font::Blob::Shared(shared);
        let harfrust_font = harfrust::Font::new(hr_blob, face_index)?;

        Some(Self {
            blob,
            face_index,
            harfrust_font,
            has_color_tables,
            units_per_em,
            size_ratio,
        })
    }

    #[inline]
    pub(crate) fn skrifa_ref(&self) -> Option<SkrifaFontRef<'_>> {
        SkrifaFontRef::from_index(self.blob.data(), self.face_index).ok()
    }

    #[inline]
    pub(crate) fn harfrust_font(&self) -> &harfrust::Font {
        &self.harfrust_font
    }

    #[inline]
    pub(crate) const fn has_color_tables(&self) -> bool {
        self.has_color_tables
    }

    #[inline]
    pub(crate) const fn units_per_em(&self) -> u16 {
        self.units_per_em
    }

    /// Corpo efetivo desta face para o tamanho de código configurado.
    #[inline]
    pub(crate) fn size_px(&self, code_font_size_px: f32) -> f32 {
        code_font_size_px * self.size_ratio
    }

    /// Verifica cobertura de um codepoint (e seletor de variação opcional) no charmap da face.
    pub(crate) fn supports_char(&self, ch: char, variation_selector: Option<char>) -> bool {
        let Some(font) = self.skrifa_ref() else {
            return false;
        };
        let charmap = font.charmap();
        if let Some(vs) = variation_selector {
            match charmap.map_variant(ch, vs) {
                Some(skrifa::charmap::MapVariant::UseDefault) => charmap.map(ch).is_some(),
                Some(skrifa::charmap::MapVariant::Variant(_)) => true,
                None => charmap.map(ch).is_some(),
            }
        } else {
            charmap.map(ch).is_some()
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct FallbackCacheKey {
    ch: char,
    variation_selector: Option<char>,
    style: FontStyleKey,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct FaceDedupKey {
    blob_id: u64,
    face_index: u32,
    ui: bool,
}

/// Gerenciador *lazy* de fontes com descoberta sob demanda e fallback automático.
pub struct FontManager {
    config: FontConfig,
    collection: Collection,
    source_cache: SourceCache,
    locale: Option<Language>,
    faces: Vec<LoadedFont>,
    face_dedup: HashMap<FaceDedupKey, FontId>,
    primary_by_style: HashMap<FontStyleKey, Option<FontId>>,
    fallback_cache: HashMap<FallbackCacheKey, Option<FontId>>,
    fallback_order: VecDeque<FallbackCacheKey>,
    registered_families: Vec<fontique::FamilyId>,
    metrics: FontMetrics,
    ui_metrics: Option<FontMetrics>,
    generation: u64,
}

impl core::fmt::Debug for FontManager {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("FontManager")
            .field("config", &self.config)
            .field("loaded_faces", &self.faces.len())
            .field("fallback_cache_len", &self.fallback_cache.len())
            .field("metrics", &self.metrics)
            .finish()
    }
}

impl FontManager {
    /// Cria um [`FontManager`] sob demanda sem escanear nem mapear fontes ansiosamente.
    pub fn new(config: FontConfig) -> Self {
        let locale = config
            .locale
            .as_deref()
            .and_then(|tag| tag.parse::<Language>().ok());

        let collection = Collection::new(CollectionOptions {
            shared: false,
            system_fonts: config.use_system_fonts,
        });
        let source_cache = SourceCache::new(SourceCacheOptions { shared: false });
        let fallback_metrics = FontMetrics::fallback(config.font_size_px);

        let mut manager = Self {
            config,
            collection,
            source_cache,
            locale,
            faces: Vec::new(),
            face_dedup: HashMap::new(),
            primary_by_style: HashMap::new(),
            fallback_cache: HashMap::new(),
            fallback_order: VecDeque::new(),
            registered_families: Vec::new(),
            metrics: fallback_metrics,
            ui_metrics: None,
            generation: 0,
        };
        manager.refresh_primary_metrics();
        manager
    }

    /// Registra uma fonte em memória (TTF/OTF/TTC) na coleção, retornando as famílias adicionadas.
    pub fn register_font_bytes(&mut self, bytes: Vec<u8>) -> Vec<fontique::FamilyId> {
        let blob = Blob::new(Arc::new(bytes));
        let registered = self.collection.register_fonts(blob, None);
        let mut families = Vec::with_capacity(registered.len());
        for (family_id, _) in registered {
            if !self.registered_families.contains(&family_id) {
                self.registered_families.push(family_id);
            }
            families.push(family_id);
        }
        self.primary_by_style.clear();
        self.fallback_cache.clear();
        self.fallback_order.clear();
        self.refresh_primary_metrics();
        families
    }

    /// Retorna a configuração atual.
    #[inline]
    pub const fn config(&self) -> &FontConfig {
        &self.config
    }

    /// Retorna o tamanho de fonte configurado em pixels.
    #[inline]
    pub const fn font_size_px(&self) -> f32 {
        self.config.font_size_px
    }

    /// Atualiza o tamanho da fonte em pixels e recalcula as métricas da fonte primária.
    pub fn set_font_size_px(&mut self, font_size_px: f32) {
        let clamped = if font_size_px.is_finite() {
            font_size_px.clamp(6.0, 128.0)
        } else {
            14.0
        };
        if (self.config.font_size_px - clamped).abs() > 1e-3 {
            self.config.font_size_px = clamped;
            self.refresh_primary_metrics();
        }
    }

    /// Reconfigura famílias, tamanho de fonte e `tab_size` (ex.: hot-reload de `config.toml`),
    /// invalidando apenas caches afetados e recalculando métricas da fonte primária.
    pub fn reconfigure(&mut self, config: FontConfig) {
        let families_changed = self.config.families != config.families;
        let locale_changed = self.config.locale != config.locale;
        self.config.families = config.families;
        self.config.tab_size = config.tab_size.max(1);
        self.config.font_size_px = if config.font_size_px.is_finite() {
            config.font_size_px.clamp(6.0, 128.0)
        } else {
            14.0
        };
        if locale_changed {
            self.locale = config
                .locale
                .as_deref()
                .and_then(|tag| tag.parse::<Language>().ok());
            self.config.locale = config.locale;
        }
        if families_changed || locale_changed {
            self.primary_by_style.clear();
            self.fallback_cache.clear();
            self.fallback_order.clear();
        }
        self.refresh_primary_metrics();
    }

    /// Retorna as métricas verticais/horizontais escaladas da fonte primária.
    #[inline]
    pub const fn metrics(&self) -> FontMetrics {
        self.metrics
    }

    /// Métricas da fonte de interface, carregada apenas quando o chrome a solicita.
    pub fn ui_metrics(&mut self) -> FontMetrics {
        if let Some(metrics) = self.ui_metrics {
            return metrics;
        }
        let metrics = self.measure_style(FontStyleKey::UI);
        self.ui_metrics = Some(metrics);
        metrics
    }

    /// Geração tipográfica: muda a cada alteração de famílias, tamanho, locale ou fontes
    /// registradas, invalidando caches derivados de shaping.
    #[inline]
    pub const fn generation(&self) -> u64 {
        self.generation
    }

    /// Quantidade de faces efetivamente carregadas sob demanda até o momento.
    #[inline]
    pub fn loaded_face_count(&self) -> usize {
        self.faces.len()
    }

    /// Retorna a face carregada correspondente a `id`.
    #[inline]
    pub(crate) fn face(&self, id: FontId) -> Option<&LoadedFont> {
        self.faces.get(usize::from(id.0))
    }

    /// Resolve (sob demanda) a fonte primária para `style`.
    pub fn primary_font(&mut self, style: FontStyleKey) -> Option<FontId> {
        if let Some(&cached) = self.primary_by_style.get(&style) {
            return cached;
        }
        let resolved = self.query_primary_font(style);
        self.primary_by_style.insert(style, resolved);
        resolved
    }

    /// Resolve a melhor face para exibir `ch` (com seletor de variação opcional `U+FE0F` / `U+FE0E`).
    pub fn resolve_font(
        &mut self,
        ch: char,
        variation_selector: Option<char>,
        style: FontStyleKey,
    ) -> Option<FontId> {
        let key = FallbackCacheKey {
            ch,
            variation_selector,
            style,
        };
        if let Some(&cached) = self.fallback_cache.get(&key) {
            return cached;
        }

        let prefer_color_emoji = variation_selector == Some(VS_EMOJI)
            || (variation_selector != Some(VS_TEXT) && is_default_emoji_presentation(ch));
        let force_monochrome = variation_selector == Some(VS_TEXT);

        let resolved = if prefer_color_emoji {
            self.query_emoji_fallback(ch, variation_selector, style)
                .or_else(|| self.resolve_standard_or_fallback(ch, variation_selector, style, false))
        } else {
            self.resolve_standard_or_fallback(ch, variation_selector, style, force_monochrome)
        };

        self.insert_fallback_cache(key, resolved);
        resolved
    }

    /// Constrói a tabela de avanços ASCII de 128 entradas em pixels para o fast-path $O(1)$.
    pub fn build_ascii_advance_table(&mut self, style: FontStyleKey) -> [f32; 128] {
        let mut table = [0.0f32; 128];
        let fallback_cell = self.metrics.cell_width;
        let location = skrifa::instance::LocationRef::default();

        let primary = self.primary_font(style);
        if let Some(font_id) = primary
            && let Some(loaded) = self.face(font_id)
            && let Some(font_ref) = loaded.skrifa_ref()
        {
            let size = skrifa::instance::Size::new(loaded.size_px(self.config.font_size_px));
            let charmap = font_ref.charmap();
            let glyph_metrics = font_ref.glyph_metrics(size, location);
            for byte in 0x20u8..=0x7Eu8 {
                let ch = byte as char;
                let adv = charmap
                    .map(ch)
                    .and_then(|gid| glyph_metrics.advance_width(gid))
                    .filter(|w| w.is_finite() && *w > 0.0)
                    .unwrap_or(fallback_cell);
                table[usize::from(byte)] = adv;
            }
            return table;
        }

        for byte in 0x20u8..=0x7Eu8 {
            table[usize::from(byte)] = fallback_cell;
        }
        table
    }

    fn resolve_standard_or_fallback(
        &mut self,
        ch: char,
        variation_selector: Option<char>,
        style: FontStyleKey,
        prefer_monochrome: bool,
    ) -> Option<FontId> {
        if let Some(primary_id) = self.primary_font(style)
            && let Some(face) = self.face(primary_id)
            && (!prefer_monochrome || !face.has_color_tables())
            && face.supports_char(ch, variation_selector)
        {
            return Some(primary_id);
        }

        let script = char_to_fontique_script(ch);
        let fallback_key = FallbackKey::new(script, self.locale.as_ref());
        self.query_fallback_for_char(
            ch,
            variation_selector,
            style,
            fallback_key,
            prefer_monochrome,
        )
        .or_else(|| self.primary_font(style))
    }

    fn query_primary_font(&mut self, style: FontStyleKey) -> Option<FontId> {
        let mut chosen: Option<(Blob<u8>, u32)> = None;
        {
            let mut query = self.collection.query(&mut self.source_cache);
            query.set_families(style_families(
                &self.registered_families,
                &self.config.families,
                style,
            ));
            query.set_attributes(style.to_fontique_attributes());
            query.matches_with(|font| {
                chosen = Some((font.blob.clone(), font.index));
                QueryStatus::Stop
            });
        }
        let (blob, index) = chosen?;
        self.intern_face(blob, index, style.ui)
    }

    fn query_emoji_fallback(
        &mut self,
        ch: char,
        variation_selector: Option<char>,
        style: FontStyleKey,
    ) -> Option<FontId> {
        let mut color_candidate: Option<(Blob<u8>, u32)> = None;
        let mut any_candidate: Option<(Blob<u8>, u32)> = None;
        {
            let mut query = self.collection.query(&mut self.source_cache);
            let mut families: Vec<QueryFamily<'_>> =
                Vec::with_capacity(self.registered_families.len() + 4);
            families.push(QueryFamily::Generic(GenericFamily::Emoji));
            for &id in &self.registered_families {
                families.push(QueryFamily::Id(id));
            }
            families.push(QueryFamily::Named("Segoe UI Emoji"));
            families.push(QueryFamily::Named("Apple Color Emoji"));
            families.push(QueryFamily::Named("Noto Color Emoji"));

            query.set_families(families);
            query.set_attributes(style.to_fontique_attributes());
            query.set_fallbacks(FallbackKey::new(
                Script::from_bytes(*b"Zsym"),
                self.locale.as_ref(),
            ));
            query.matches_with(|font| {
                if let Ok(skrifa_ref) = SkrifaFontRef::from_index(font.blob.data(), font.index) {
                    let has_glyph = skrifa_supports(&skrifa_ref, ch, variation_selector);
                    if has_glyph {
                        let is_color = skrifa_ref.colr().is_ok()
                            || skrifa_ref.cbdt().is_ok()
                            || skrifa_ref.sbix().is_ok();
                        if is_color {
                            color_candidate = Some((font.blob.clone(), font.index));
                            return QueryStatus::Stop;
                        }
                        if any_candidate.is_none() {
                            any_candidate = Some((font.blob.clone(), font.index));
                        }
                    }
                }
                QueryStatus::Continue
            });
        }

        let (blob, index) = color_candidate.or(any_candidate)?;
        self.intern_face(blob, index, style.ui)
    }

    fn query_fallback_for_char(
        &mut self,
        ch: char,
        variation_selector: Option<char>,
        style: FontStyleKey,
        fallback_key: FallbackKey,
        prefer_monochrome: bool,
    ) -> Option<FontId> {
        let mut preferred: Option<(Blob<u8>, u32)> = None;
        let mut secondary: Option<(Blob<u8>, u32)> = None;
        {
            let mut query = self.collection.query(&mut self.source_cache);
            let mut families =
                style_families(&self.registered_families, &self.config.families, style);
            families.push(QueryFamily::Generic(GenericFamily::Emoji));

            query.set_families(families);
            query.set_attributes(style.to_fontique_attributes());
            query.set_fallbacks(fallback_key);
            query.matches_with(|font| {
                if let Ok(skrifa_ref) = SkrifaFontRef::from_index(font.blob.data(), font.index)
                    && skrifa_supports(&skrifa_ref, ch, variation_selector)
                {
                    let is_color = skrifa_ref.colr().is_ok()
                        || skrifa_ref.cbdt().is_ok()
                        || skrifa_ref.sbix().is_ok();
                    if prefer_monochrome && is_color {
                        if secondary.is_none() {
                            secondary = Some((font.blob.clone(), font.index));
                        }
                        return QueryStatus::Continue;
                    }
                    preferred = Some((font.blob.clone(), font.index));
                    return QueryStatus::Stop;
                }
                QueryStatus::Continue
            });
        }

        let (blob, index) = preferred.or(secondary)?;
        self.intern_face(blob, index, style.ui)
    }

    fn intern_face(&mut self, blob: Blob<u8>, face_index: u32, ui: bool) -> Option<FontId> {
        let key = FaceDedupKey {
            blob_id: blob.id(),
            face_index,
            ui,
        };
        if let Some(&existing) = self.face_dedup.get(&key) {
            return Some(existing);
        }
        let next_idx = u16::try_from(self.faces.len()).ok()?;
        let loaded = LoadedFont::from_blob(blob, face_index, if ui { UI_SIZE_RATIO } else { 1.0 })?;
        let id = FontId(next_idx);
        self.faces.push(loaded);
        self.face_dedup.insert(key, id);
        Some(id)
    }

    fn insert_fallback_cache(&mut self, key: FallbackCacheKey, value: Option<FontId>) {
        if self.fallback_cache.len() >= FALLBACK_CACHE_CAPACITY
            && let Some(oldest) = self.fallback_order.pop_front()
        {
            self.fallback_cache.remove(&oldest);
        }
        self.fallback_cache.insert(key, value);
        self.fallback_order.push_back(key);
    }

    fn refresh_primary_metrics(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.ui_metrics = None;
        self.metrics = self.measure_style(FontStyleKey::default());
    }

    fn measure_style(&mut self, style: FontStyleKey) -> FontMetrics {
        let code_size_px = self.config.font_size_px.max(4.0);
        let fallback = FontMetrics::fallback(code_size_px);
        let Some(font_id) = self.primary_font(style) else {
            return fallback;
        };
        let Some(loaded) = self.face(font_id) else {
            return fallback;
        };
        let Some(font_ref) = loaded.skrifa_ref() else {
            return fallback;
        };
        let size_px = loaded.size_px(code_size_px);

        let size = skrifa::instance::Size::new(size_px);
        let loc = skrifa::instance::LocationRef::default();
        let m = font_ref.metrics(size, loc);
        let ascent = m.ascent.max(1.0);
        let descent = (-m.descent).max(1.0);
        let leading = m.leading.max(0.0);
        let line_height = (ascent + descent + leading).ceil().max(size_px);

        let glyph_metrics = font_ref.glyph_metrics(size, loc);
        let charmap = font_ref.charmap();
        let cell_width = charmap
            .map('0')
            .or_else(|| charmap.map(' '))
            .and_then(|gid| glyph_metrics.advance_width(gid))
            .filter(|w| w.is_finite() && *w > 0.0)
            .unwrap_or(fallback.cell_width);

        let (underline_offset, stroke_size) = match m.underline {
            Some(u) => ((-u.offset).max(1.0), u.thickness.clamp(1.0, 3.0)),
            None => (fallback.underline_offset, fallback.stroke_size),
        };

        FontMetrics {
            font_size_px: size_px,
            ascent,
            descent,
            leading,
            line_height,
            cell_width,
            underline_offset,
            stroke_size,
        }
    }
}

/// Cadeia de famílias consultada para `style`: a de código, precedida pela proporcional
/// do sistema quando o texto pertence à interface.
fn style_families<'a>(
    registered: &[fontique::FamilyId],
    configured: &'a [String],
    style: FontStyleKey,
) -> Vec<QueryFamily<'a>> {
    let mut families = Vec::with_capacity(registered.len() + configured.len() + 6);
    if style.ui {
        families.extend(UI_FAMILIES.map(QueryFamily::Named));
        families.push(QueryFamily::Generic(GenericFamily::SystemUi));
        families.push(QueryFamily::Generic(GenericFamily::SansSerif));
    }
    families.extend(registered.iter().map(|&id| QueryFamily::Id(id)));
    families.extend(configured.iter().map(|name| QueryFamily::Named(name)));
    families.push(QueryFamily::Generic(GenericFamily::Monospace));
    families.push(QueryFamily::Generic(GenericFamily::SansSerif));
    families
}

#[inline]
fn skrifa_supports(font: &SkrifaFontRef<'_>, ch: char, variation_selector: Option<char>) -> bool {
    let charmap = font.charmap();
    if let Some(vs) = variation_selector {
        match charmap.map_variant(ch, vs) {
            Some(skrifa::charmap::MapVariant::UseDefault) => charmap.map(ch).is_some(),
            Some(skrifa::charmap::MapVariant::Variant(_)) => true,
            None => charmap.map(ch).is_some(),
        }
    } else {
        charmap.map(ch).is_some()
    }
}

/// Mapeia o script ISO-15924 principal de um caractere Unicode para `fontique::Script`.
#[inline]
pub(crate) fn char_to_fontique_script(ch: char) -> Script {
    let cp = ch as u32;
    let tag: [u8; 4] = match cp {
        0x0041..=0x007A | 0x00C0..=0x024F | 0x1E00..=0x1EFF | 0x2C60..=0x2C7F | 0xA720..=0xA7FF => {
            *b"Latn"
        }
        0x0370..=0x03FF | 0x1F00..=0x1FFF => *b"Grek",
        0x0400..=0x052F | 0x2DE0..=0x2DFF | 0xA640..=0xA69F => *b"Cyrl",
        0x0530..=0x058F => *b"Armn",
        0x0590..=0x05FF => *b"Hebr",
        0x0600..=0x06FF | 0x0750..=0x077F | 0x08A0..=0x08FF | 0xFB50..=0xFDFF | 0xFE70..=0xFEFF => {
            *b"Arab"
        }
        0x0900..=0x097F => *b"Deva",
        0x0980..=0x09FF => *b"Beng",
        0x0A00..=0x0A7F => *b"Guru",
        0x0A80..=0x0AFF => *b"Gujr",
        0x0B00..=0x0B7F => *b"Orya",
        0x0B80..=0x0BFF => *b"Taml",
        0x0C00..=0x0C7F => *b"Telu",
        0x0C80..=0x0CFF => *b"Knda",
        0x0D00..=0x0D7F => *b"Mlym",
        0x0D80..=0x0DFF => *b"Sinh",
        0x0E00..=0x0E7F => *b"Thai",
        0x0E80..=0x0EFF => *b"Laoo",
        0x0F00..=0x0FFF => *b"Tibt",
        0x1000..=0x109F => *b"Mymr",
        0x10A0..=0x10FF | 0x1C90..=0x1CBF => *b"Geor",
        0x1100..=0x11FF | 0x3130..=0x318F | 0xAC00..=0xD7AF => *b"Hang",
        0x1200..=0x139F => *b"Ethi",
        0x13A0..=0x13FF => *b"Cher",
        0x1780..=0x17FF => *b"Khmr",
        0x3040..=0x309F => *b"Hira",
        0x30A0..=0x30FF | 0x31F0..=0x31FF => *b"Kana",
        0x3100..=0x312F => *b"Bopo",
        0x2E80..=0x2FFF
        | 0x3400..=0x4DBF
        | 0x4E00..=0x9FFF
        | 0xF900..=0xFAFF
        | 0x20000..=0x323AF => *b"Hani",
        0x2800..=0x28FF => *b"Brai",
        _ if is_default_emoji_presentation(ch) => *b"Zsym",
        _ => *b"Zyyy",
    };
    Script::from_bytes(tag)
}

/// Heurística compacta para codepoints com apresentação Emoji padrão (UAX #51).
#[inline]
pub(crate) fn is_default_emoji_presentation(ch: char) -> bool {
    let cp = ch as u32;
    matches!(
        cp,
        0x231A..=0x231B
            | 0x23E9..=0x23EC
            | 0x23F0
            | 0x23F3
            | 0x25FD..=0x25FE
            | 0x2614..=0x2615
            | 0x2648..=0x2653
            | 0x267F
            | 0x2693
            | 0x26A1
            | 0x26AA..=0x26AB
            | 0x26BD..=0x26BE
            | 0x26C4..=0x26C5
            | 0x26CE
            | 0x26D4
            | 0x26EA
            | 0x26F2..=0x26F3
            | 0x26F5
            | 0x26FA
            | 0x26FD
            | 0x2705
            | 0x270A..=0x270B
            | 0x2728
            | 0x274C
            | 0x274E
            | 0x2753..=0x2755
            | 0x2757
            | 0x2795..=0x2797
            | 0x27B0
            | 0x27BF
            | 0x2B1B..=0x2B1C
            | 0x2B50
            | 0x2B55
            | 0x1F004
            | 0x1F0CF
            | 0x1F18E
            | 0x1F191..=0x1F19A
            | 0x1F1E6..=0x1F1FF
            | 0x1F201
            | 0x1F21A
            | 0x1F22F
            | 0x1F232..=0x1F236
            | 0x1F238..=0x1F23A
            | 0x1F250..=0x1F251
            | 0x1F300..=0x1F64F
            | 0x1F680..=0x1F6FF
            | 0x1F7E0..=0x1F7EB
            | 0x1F900..=0x1F9FF
            | 0x1FA70..=0x1FAFF
    )
}
