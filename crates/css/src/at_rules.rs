use crate::parser::{Rule, AtRule};
use crate::media_query::MediaQueryList;
use crate::selectors::SelectorList;
use smallvec::SmallVec;

#[derive(Debug, Clone)]
pub struct AtRuleParser;

impl AtRuleParser {
    pub fn new() -> Self {
        Self
    }

    pub fn parse(&self, at_rule: &AtRule) -> Result<ParsedAtRule, String> {
        match at_rule.name.as_str() {
            "media" => self.parse_media(at_rule),
            "supports" => self.parse_supports(at_rule),
            "font-face" => self.parse_font_face(at_rule),
            "keyframes" => self.parse_keyframes(at_rule),
            "layer" => self.parse_layer(at_rule),
            "container" => self.parse_container(at_rule),
            "scope" => self.parse_scope(at_rule),
            "starting-style" => self.parse_starting_style(at_rule),
            "property" => self.parse_property(at_rule),
            "namespace" => self.parse_namespace(at_rule),
            "page" => self.parse_page(at_rule),
            "counter-style" => self.parse_counter_style(at_rule),
            "font-feature-values" => self.parse_font_feature_values(at_rule),
            "viewport" => self.parse_viewport(at_rule),
            "charset" => self.parse_charset(at_rule),
            "import" => self.parse_import(at_rule),
            _ => Ok(ParsedAtRule::Unknown(at_rule.clone())),
        }
    }

    fn parse_media(&self, at_rule: &AtRule) -> Result<ParsedAtRule, String> {
        let media_query = MediaQueryList::parse(&at_rule.prelude)?;
        let rules = at_rule.block.as_ref().map(|r| r.iter().filter_map(|r| match r {
            Rule::Qualified(q) => Some(q.clone()),
            _ => None,
        }).collect()).unwrap_or_default();
        Ok(ParsedAtRule::Media(MediaRule {
            media_query,
            rules,
        }))
    }

    fn parse_supports(&self, at_rule: &AtRule) -> Result<ParsedAtRule, String> {
        let condition = parse_supports_condition(&at_rule.prelude)?;
        let rules = at_rule.block.as_ref().map(|r| r.iter().filter_map(|r| match r {
            Rule::Qualified(q) => Some(q.clone()),
            _ => None,
        }).collect()).unwrap_or_default();
        Ok(ParsedAtRule::Supports(SupportsRule {
            condition,
            rules,
        }))
    }

    fn parse_font_face(&self, at_rule: &AtRule) -> Result<ParsedAtRule, String> {
        let descriptors = at_rule.block.as_ref().map(|r| r.iter().filter_map(|r| match r {
            Rule::Qualified(q) => Some(q.clone()),
            _ => None,
        }).collect()).unwrap_or_default();
        Ok(ParsedAtRule::FontFace(FontFaceRule { descriptors }))
    }

    fn parse_keyframes(&self, at_rule: &AtRule) -> Result<ParsedAtRule, String> {
        let name = parse_keyframes_name(&at_rule.prelude)?;
        let keyframes = at_rule.block.as_ref().map(|r| r.iter().filter_map(|r| match r {
            Rule::Qualified(q) => Some(KeyframeRule {
                selector: q.prelude.clone(),
                declarations: q.block.clone(),
            }),
            _ => None,
        }).collect()).unwrap_or_default();
        Ok(ParsedAtRule::Keyframes(KeyframesRule { name, keyframes }))
    }

    fn parse_layer(&self, at_rule: &AtRule) -> Result<ParsedAtRule, String> {
        let name = parse_layer_name(&at_rule.prelude)?;
        let rules = at_rule.block.as_ref().map(|r| r.iter().filter_map(|r| match r {
            Rule::Qualified(q) => Some(q.clone()),
            _ => None,
        }).collect()).unwrap_or_default();
        Ok(ParsedAtRule::Layer(LayerRule { name, rules }))
    }

    fn parse_container(&self, at_rule: &AtRule) -> Result<ParsedAtRule, String> {
        let name = parse_container_name(&at_rule.prelude)?;
        let condition = parse_container_condition(&at_rule.prelude)?;
        let rules = at_rule.block.as_ref().map(|r| r.iter().filter_map(|r| match r {
            Rule::Qualified(q) => Some(q.clone()),
            _ => None,
        }).collect()).unwrap_or_default();
        Ok(ParsedAtRule::Container(ContainerRule { name, condition, rules }))
    }

    fn parse_scope(&self, at_rule: &AtRule) -> Result<ParsedAtRule, String> {
        let root = parse_scope_root(&at_rule.prelude)?;
        let limit = parse_scope_limit(&at_rule.prelude)?;
        let rules = at_rule.block.as_ref().map(|r| r.iter().filter_map(|r| match r {
            Rule::Qualified(q) => Some(q.clone()),
            _ => None,
        }).collect()).unwrap_or_default();
        Ok(ParsedAtRule::Scope(ScopeRule { root, limit, rules }))
    }

    fn parse_starting_style(&self, at_rule: &AtRule) -> Result<ParsedAtRule, String> {
        let rules = at_rule.block.as_ref().map(|r| r.iter().filter_map(|r| match r {
            Rule::Qualified(q) => Some(q.clone()),
            _ => None,
        }).collect()).unwrap_or_default();
        Ok(ParsedAtRule::StartingStyle(StartingStyleRule { rules }))
    }

    fn parse_property(&self, at_rule: &AtRule) -> Result<ParsedAtRule, String> {
        let descriptors = at_rule.block.as_ref().map(|r| r.iter().filter_map(|r| match r {
            Rule::Qualified(q) => Some(q.clone()),
            _ => None,
        }).collect()).unwrap_or_default();
        Ok(ParsedAtRule::Property(PropertyRule { descriptors }))
    }

    fn parse_namespace(&self, at_rule: &AtRule) -> Result<ParsedAtRule, String> {
        let prefix = parse_namespace_prefix(&at_rule.prelude)?;
        let uri = parse_namespace_uri(&at_rule.prelude)?;
        Ok(ParsedAtRule::Namespace(NamespaceRule { prefix, uri }))
    }

    fn parse_page(&self, at_rule: &AtRule) -> Result<ParsedAtRule, String> {
        let selector = parse_page_selector(&at_rule.prelude)?;
        let declarations = at_rule.block.as_ref().map(|r| r.iter().filter_map(|r| match r {
            Rule::Qualified(q) => Some(q.clone()),
            _ => None,
        }).collect()).unwrap_or_default();
        Ok(ParsedAtRule::Page(PageRule { selector, declarations }))
    }

    fn parse_counter_style(&self, at_rule: &AtRule) -> Result<ParsedAtRule, String> {
        let name = parse_counter_style_name(&at_rule.prelude)?;
        let descriptors = at_rule.block.as_ref().map(|r| r.iter().filter_map(|r| match r {
            Rule::Qualified(q) => Some(q.clone()),
            _ => None,
        }).collect()).unwrap_or_default();
        Ok(ParsedAtRule::CounterStyle(CounterStyleRule { name, descriptors }))
    }

    fn parse_font_feature_values(&self, at_rule: &AtRule) -> Result<ParsedAtRule, String> {
        let font_family = parse_font_family(&at_rule.prelude)?;
        let descriptors = at_rule.block.as_ref().map(|r| r.iter().filter_map(|r| match r {
            Rule::Qualified(q) => Some(q.clone()),
            _ => None,
        }).collect()).unwrap_or_default();
        Ok(ParsedAtRule::FontFeatureValues(FontFeatureValuesRule { font_family, descriptors }))
    }

    fn parse_viewport(&self, at_rule: &AtRule) -> Result<ParsedAtRule, String> {
        let descriptors = at_rule.block.as_ref().map(|r| r.iter().filter_map(|r| match r {
            Rule::Qualified(q) => Some(q.clone()),
            _ => None,
        }).collect()).unwrap_or_default();
        Ok(ParsedAtRule::Viewport(ViewportRule { descriptors }))
    }

    fn parse_charset(&self, at_rule: &AtRule) -> Result<ParsedAtRule, String> {
        let encoding = parse_charset_encoding(&at_rule.prelude)?;
        Ok(ParsedAtRule::Charset(CharsetRule { encoding }))
    }

    fn parse_import(&self, at_rule: &AtRule) -> Result<ParsedAtRule, String> {
        let url = parse_import_url(&at_rule.prelude)?;
        let media = parse_import_media(&at_rule.prelude)?;
        let layer = parse_import_layer(&at_rule.prelude)?;
        Ok(ParsedAtRule::Import(ImportRule { url, media, layer }))
    }
}

#[derive(Debug, Clone)]
pub enum ParsedAtRule {
    Media(MediaRule),
    Supports(SupportsRule),
    FontFace(FontFaceRule),
    Keyframes(KeyframesRule),
    Layer(LayerRule),
    Container(ContainerRule),
    Scope(ScopeRule),
    StartingStyle(StartingStyleRule),
    Property(PropertyRule),
    Namespace(NamespaceRule),
    Page(PageRule),
    CounterStyle(CounterStyleRule),
    FontFeatureValues(FontFeatureValuesRule),
    Viewport(ViewportRule),
    Charset(CharsetRule),
    Import(ImportRule),
    Unknown(AtRule),
}

#[derive(Debug, Clone)]
pub struct MediaRule {
    pub media_query: MediaQueryList,
    pub rules: Vec<crate::parser::QualifiedRule>,
}

#[derive(Debug, Clone)]
pub struct SupportsRule {
    pub condition: SupportsCondition,
    pub rules: Vec<crate::parser::QualifiedRule>,
}

#[derive(Debug, Clone)]
pub enum SupportsCondition {
    Not(Box<SupportsCondition>),
    And(Vec<SupportsCondition>),
    Or(Vec<SupportsCondition>),
    Declaration(String, Vec<crate::tokenizer::Token>),
    Function(String, Vec<SupportsCondition>),
}

#[derive(Debug, Clone)]
pub struct FontFaceRule {
    pub descriptors: Vec<crate::parser::QualifiedRule>,
}

#[derive(Debug, Clone)]
pub struct KeyframesRule {
    pub name: String,
    pub keyframes: Vec<KeyframeRule>,
}

#[derive(Debug, Clone)]
pub struct KeyframeRule {
    pub selector: SelectorList,
    pub declarations: Vec<crate::parser::Declaration>,
}

#[derive(Debug, Clone)]
pub struct LayerRule {
    pub name: Option<String>,
    pub rules: Vec<crate::parser::QualifiedRule>,
}

#[derive(Debug, Clone)]
pub struct ContainerRule {
    pub name: Option<String>,
    pub condition: ContainerCondition,
    pub rules: Vec<crate::parser::QualifiedRule>,
}

#[derive(Debug, Clone)]
pub enum ContainerCondition {
    Size(ContainerSizeCondition),
    Style(SupportsCondition),
    Name(String),
}

#[derive(Debug, Clone)]
pub struct ContainerSizeCondition {
    pub features: Vec<ContainerFeature>,
}

#[derive(Debug, Clone)]
pub struct ContainerFeature {
    pub name: String,
    pub value: Option<crate::tokenizer::Token>,
}

#[derive(Debug, Clone)]
pub struct ScopeRule {
    pub root: Option<SelectorList>,
    pub limit: Option<SelectorList>,
    pub rules: Vec<crate::parser::QualifiedRule>,
}

#[derive(Debug, Clone)]
pub struct StartingStyleRule {
    pub rules: Vec<crate::parser::QualifiedRule>,
}

#[derive(Debug, Clone)]
pub struct PropertyRule {
    pub descriptors: Vec<crate::parser::QualifiedRule>,
}

#[derive(Debug, Clone)]
pub struct NamespaceRule {
    pub prefix: Option<String>,
    pub uri: String,
}

#[derive(Debug, Clone)]
pub struct PageRule {
    pub selector: Option<SelectorList>,
    pub declarations: Vec<crate::parser::QualifiedRule>,
}

#[derive(Debug, Clone)]
pub struct CounterStyleRule {
    pub name: String,
    pub descriptors: Vec<crate::parser::QualifiedRule>,
}

#[derive(Debug, Clone)]
pub struct FontFeatureValuesRule {
    pub font_family: String,
    pub descriptors: Vec<crate::parser::QualifiedRule>,
}

#[derive(Debug, Clone)]
pub struct ViewportRule {
    pub descriptors: Vec<crate::parser::QualifiedRule>,
}

#[derive(Debug, Clone)]
pub struct CharsetRule {
    pub encoding: String,
}

#[derive(Debug, Clone)]
pub struct ImportRule {
    pub url: String,
    pub media: Option<MediaQueryList>,
    pub layer: Option<String>,
}

fn parse_supports_condition(_prelude: &[crate::tokenizer::Token]) -> Result<SupportsCondition, String> {
    Ok(SupportsCondition::Declaration(String::new(), Vec::new()))
}

fn parse_keyframes_name(_prelude: &[crate::tokenizer::Token]) -> Result<String, String> {
    Ok(String::new())
}

fn parse_layer_name(_prelude: &[crate::tokenizer::Token]) -> Result<Option<String>, String> {
    Ok(None)
}

fn parse_container_name(_prelude: &[crate::tokenizer::Token]) -> Result<Option<String>, String> {
    Ok(None)
}

fn parse_container_condition(_prelude: &[crate::tokenizer::Token]) -> Result<ContainerCondition, String> {
    Ok(ContainerCondition::Name(String::new()))
}

fn parse_scope_root(_prelude: &[crate::tokenizer::Token]) -> Result<Option<SelectorList>, String> {
    Ok(None)
}

fn parse_scope_limit(_prelude: &[crate::tokenizer::Token]) -> Result<Option<SelectorList>, String> {
    Ok(None)
}

fn parse_namespace_prefix(_prelude: &[crate::tokenizer::Token]) -> Result<Option<String>, String> {
    Ok(None)
}

fn parse_namespace_uri(_prelude: &[crate::tokenizer::Token]) -> Result<String, String> {
    Ok(String::new())
}

fn parse_page_selector(_prelude: &[crate::tokenizer::Token]) -> Result<Option<SelectorList>, String> {
    Ok(None)
}

fn parse_counter_style_name(_prelude: &[crate::tokenizer::Token]) -> Result<String, String> {
    Ok(String::new())
}

fn parse_font_family(_prelude: &[crate::tokenizer::Token]) -> Result<String, String> {
    Ok(String::new())
}

fn parse_charset_encoding(_prelude: &[crate::tokenizer::Token]) -> Result<String, String> {
    Ok(String::new())
}

fn parse_import_url(_prelude: &[crate::tokenizer::Token]) -> Result<String, String> {
    Ok(String::new())
}

fn parse_import_media(_prelude: &[crate::tokenizer::Token]) -> Result<Option<MediaQueryList>, String> {
    Ok(None)
}

fn parse_import_layer(_prelude: &[crate::tokenizer::Token]) -> Result<Option<String>, String> {
    Ok(None)
}

impl Default for AtRuleParser {
    fn default() -> Self {
        Self::new()
    }
}