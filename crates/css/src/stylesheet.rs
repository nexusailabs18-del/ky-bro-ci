use crate::parser::{Stylesheet as ParsedStylesheet, Rule, QualifiedRule, AtRule, Declaration};
use crate::cascade::{Cascade, CascadeOrigin, Importance, Layer, LayerOrder};
use crate::selectors::SelectorList;
use crate::media_query::MediaQueryList;
use crate::properties::PropertyId;
use smallvec::SmallVec;
use std::collections::HashMap;

#[derive(Debug, Clone)]
pub struct Stylesheet {
    pub origin: StyleSheetOrigin,
    pub title: Option<StyleSheetTitle>,
    pub media: MediaList,
    pub owner_node: Option<OwnerNode>,
    pub parent: Option<Box<Stylesheet>>,
    pub href: Option<String>,
    pub disabled: bool,
    pub rules: CssRules,
    pub cascade: Cascade,
    pub layer_order: LayerOrder,
}

impl Stylesheet {
    pub fn new(origin: StyleSheetOrigin) -> Self {
        Self {
            origin,
            title: None,
            media: MediaList::new(),
            owner_node: None,
            parent: None,
            href: None,
            disabled: false,
            rules: CssRules::new(),
            cascade: Cascade::new(),
            layer_order: LayerOrder::new(),
        }
    }

    pub fn parse(css: &str, origin: StyleSheetOrigin) -> Result<Self, String> {
        let mut parser = crate::parser::CssParser::new(css);
        let parsed = parser.parse_stylesheet()?;
        let mut sheet = Self::new(origin);
        sheet.add_rules(parsed.rules);
        Ok(sheet)
    }

    fn add_rules(&mut self, rules: Vec<Rule>) {
        for rule in rules {
            self.rules.insert(rule);
        }
    }

    pub fn add_import(&mut self, url: String, media: MediaQueryList, layer: Option<String>) {
        self.rules.insert(Rule::AtRule(crate::parser::AtRule {
            name: "import".to_string(),
            prelude: vec![],
            block: None,
        }));
    }

    pub fn compute_cascade(&mut self) {
        self.cascade.compute();
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum StyleSheetOrigin {
    UserAgent,
    User,
    Author,
}

#[derive(Debug, Clone)]
pub struct StyleSheetTitle(pub String);

#[derive(Debug, Clone, Default)]
pub struct MediaList {
    pub queries: Vec<MediaQueryList>,
}

impl MediaList {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn append(&mut self, query: MediaQueryList) {
        self.queries.push(query);
    }

    pub fn matches(&self, features: &crate::media_query::MediaFeatures) -> bool {
        self.queries.is_empty() || self.queries.iter().any(|q| q.matches(features))
    }
}

#[derive(Debug, Clone)]
pub struct OwnerNode;

#[derive(Debug, Clone, Default)]
pub struct CssRules {
    pub rules: Vec<CssRule>,
}

impl CssRules {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&mut self, rule: Rule) {
        self.rules.push(CssRule::from_parser_rule(rule));
    }

    pub fn len(&self) -> usize {
        self.rules.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }
}

#[derive(Debug, Clone)]
pub enum CssRule {
    Style(StyleRule),
    Import(StylesheetImportRule),
    Media(StylesheetMediaRule),
    FontFace(StylesheetFontFaceRule),
    Keyframes(StylesheetKeyframesRule),
    Layer(StylesheetLayerRule),
    Container(StylesheetContainerRule),
    Scope(StylesheetScopeRule),
    StartingStyle(StylesheetStartingStyleRule),
    Property(StylesheetPropertyRule),
    Namespace(StylesheetNamespaceRule),
    Page(StylesheetPageRule),
    CounterStyle(StylesheetCounterStyleRule),
    FontFeatureValues(StylesheetFontFeatureValuesRule),
    Viewport(StylesheetViewportRule),
    Charset(StylesheetCharsetRule),
    NamespacePrefix(StylesheetNamespacePrefixRule),
}

impl CssRule {
    fn from_parser_rule(rule: Rule) -> Self {
        match rule {
            Rule::Qualified(q) => CssRule::Style(StyleRule {
                selector: q.prelude,
                declarations: q.block,
            }),
            Rule::AtRule(a) => match a.name.as_str() {
                "import" => CssRule::Import(StylesheetImportRule { url: String::new(), media: None, layer: None }),
                "media" => CssRule::Media(StylesheetMediaRule { media_query: MediaQueryList::new(), rules: Vec::new() }),
                "font-face" => CssRule::FontFace(StylesheetFontFaceRule { descriptors: Vec::new(), parsed: None }),
                "keyframes" => CssRule::Keyframes(StylesheetKeyframesRule { name: String::new(), keyframes: Vec::new() }),
                "layer" => CssRule::Layer(StylesheetLayerRule { name: None, rules: Vec::new() }),
                "container" => CssRule::Container(StylesheetContainerRule { name: None, condition: None, rules: Vec::new() }),
                "scope" => CssRule::Scope(StylesheetScopeRule { root: None, limit: None, rules: Vec::new() }),
                "starting-style" => CssRule::StartingStyle(StylesheetStartingStyleRule { rules: Vec::new() }),
                "property" => CssRule::Property(StylesheetPropertyRule { descriptors: Vec::new() }),
                "namespace" => CssRule::Namespace(StylesheetNamespaceRule { prefix: None, uri: String::new() }),
                "page" => CssRule::Page(StylesheetPageRule { selector: None, declarations: Vec::new() }),
                "counter-style" => CssRule::CounterStyle(StylesheetCounterStyleRule { name: String::new(), descriptors: Vec::new() }),
                "font-feature-values" => CssRule::FontFeatureValues(StylesheetFontFeatureValuesRule { font_family: String::new(), descriptors: Vec::new() }),
                "viewport" => CssRule::Viewport(StylesheetViewportRule { descriptors: Vec::new() }),
                "charset" => CssRule::Charset(StylesheetCharsetRule { encoding: String::new() }),
                _ => CssRule::Style(StyleRule { selector: SelectorList::new(), declarations: Vec::new() }),
            },
        }
    }
}

#[derive(Debug, Clone)]
pub struct StyleRule {
    pub selector: SelectorList,
    pub declarations: Vec<Declaration>,
}

#[derive(Debug, Clone)]
pub struct StylesheetImportRule {
    pub url: String,
    pub media: Option<MediaQueryList>,
    pub layer: Option<String>,
}

#[derive(Debug, Clone)]
pub struct StylesheetMediaRule {
    pub media_query: MediaQueryList,
    pub rules: Vec<CssRule>,
}

#[derive(Debug, Clone)]
pub struct StylesheetFontFaceRule {
    pub descriptors: Vec<QualifiedRule>,
    /// Parsed `@font-face` descriptors (font-family, src, weight, style,
    /// stretch, unicode-range). Populated by callers via
    /// [`crate::font::parse_font_face_descriptors`]; `None` when the block
    /// has not been parsed yet. Kept `Option` so a malformed `@font-face`
    /// never aborts a stylesheet.
    pub parsed: Option<crate::font::FontFaceDescriptor>,
}

impl StylesheetFontFaceRule {
    /// Parse the raw descriptor block text (the content between the `@font-face`
    /// braces) into [`crate::font::FontFaceDescriptor`] and store it.
    pub fn parse_block(&mut self, block: &str) {
        self.parsed = Some(crate::font::parse_font_face_descriptors(block));
    }
}

#[derive(Debug, Clone)]
pub struct StylesheetKeyframesRule {
    pub name: String,
    pub keyframes: Vec<KeyframeRule>,
}

#[derive(Debug, Clone)]
pub struct KeyframeRule {
    pub selector: SelectorList,
    pub declarations: Vec<Declaration>,
}

#[derive(Debug, Clone)]
pub struct StylesheetLayerRule {
    pub name: Option<String>,
    pub rules: Vec<CssRule>,
}

#[derive(Debug, Clone)]
pub struct StylesheetContainerRule {
    pub name: Option<String>,
    pub condition: Option<ContainerCondition>,
    pub rules: Vec<CssRule>,
}

#[derive(Debug, Clone)]
pub enum ContainerCondition {
    Size(ContainerSizeCondition),
    Style(crate::at_rules::SupportsCondition),
    Name(String),
}

#[derive(Debug, Clone)]
pub struct ContainerSizeCondition {
    pub features: Vec<ContainerFeature>,
}

#[derive(Debug, Clone)]
pub struct ContainerFeature {
    pub name: String,
    pub value: Option<Token>,
}

#[derive(Debug, Clone)]
pub struct StylesheetScopeRule {
    pub root: Option<SelectorList>,
    pub limit: Option<SelectorList>,
    pub rules: Vec<CssRule>,
}

#[derive(Debug, Clone)]
pub struct StylesheetStartingStyleRule {
    pub rules: Vec<CssRule>,
}

#[derive(Debug, Clone)]
pub struct StylesheetPropertyRule {
    pub descriptors: Vec<QualifiedRule>,
}

#[derive(Debug, Clone)]
pub struct StylesheetNamespaceRule {
    pub prefix: Option<String>,
    pub uri: String,
}

#[derive(Debug, Clone)]
pub struct StylesheetPageRule {
    pub selector: Option<SelectorList>,
    pub declarations: Vec<QualifiedRule>,
}

#[derive(Debug, Clone)]
pub struct StylesheetCounterStyleRule {
    pub name: String,
    pub descriptors: Vec<QualifiedRule>,
}

#[derive(Debug, Clone)]
pub struct StylesheetFontFeatureValuesRule {
    pub font_family: String,
    pub descriptors: Vec<QualifiedRule>,
}

#[derive(Debug, Clone)]
pub struct StylesheetViewportRule {
    pub descriptors: Vec<QualifiedRule>,
}

#[derive(Debug, Clone)]
pub struct StylesheetCharsetRule {
    pub encoding: String,
}

#[derive(Debug, Clone)]
pub struct StylesheetNamespacePrefixRule {
    pub prefix: String,
    pub uri: String,
}

#[derive(Debug, Clone, Default)]
pub struct StylesheetList {
    pub sheets: Vec<Stylesheet>,
}

impl StylesheetList {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add(&mut self, sheet: Stylesheet) -> usize {
        let index = self.sheets.len();
        self.sheets.push(sheet);
        index
    }

    pub fn get(&self, index: usize) -> Option<&Stylesheet> {
        self.sheets.get(index)
    }

    pub fn len(&self) -> usize {
        self.sheets.len()
    }
}