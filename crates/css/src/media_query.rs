use crate::tokenizer::Token;
use smallvec::SmallVec;

#[derive(Debug, Clone)]
pub struct MediaQueryList {
    pub queries: Vec<MediaQuery>,
}

impl MediaQueryList {
    pub fn parse(tokens: &[Token]) -> Result<Self, String> {
        let mut queries = Vec::new();
        let mut current = Vec::new();
        
        for token in tokens {
            match &token.token_type {
                crate::tokenizer::TokenType::Comma => {
                    if !current.is_empty() {
                        queries.push(MediaQuery::parse(&current)?);
                        current.clear();
                    }
                }
                _ => current.push(token.clone()),
            }
        }
        
        if !current.is_empty() {
            queries.push(MediaQuery::parse(&current)?);
        }
        
        Ok(Self { queries })
    }

    pub fn matches(&self, media_features: &MediaFeatures) -> bool {
        self.queries.iter().any(|q| q.matches(media_features))
    }
}

#[derive(Debug, Clone)]
pub struct MediaQuery {
    pub modifier: MediaQueryModifier,
    pub media_type: Option<MediaType>,
    pub condition: Option<MediaCondition>,
}

impl MediaQuery {
    pub fn parse(tokens: &[Token]) -> Result<Self, String> {
        let mut modifier = MediaQueryModifier::None;
        let mut media_type = None;
        let mut condition_tokens = Vec::new();
        let mut in_condition = false;
        
        for token in tokens {
            match &token.token_type {
                crate::tokenizer::TokenType::Ident(s) if s == "not" && !in_condition => {
                    modifier = MediaQueryModifier::Not;
                }
                crate::tokenizer::TokenType::Ident(s) if s == "only" && !in_condition => {
                    modifier = MediaQueryModifier::Only;
                }
                crate::tokenizer::TokenType::Ident(s) if media_type.is_none() && !in_condition => {
                    media_type = Some(MediaType::from_str(s));
                }
                crate::tokenizer::TokenType::Ident(s) if s == "and" => {
                    in_condition = true;
                }
                _ => {
                    in_condition = true;
                    condition_tokens.push(token.clone());
                }
            }
        }
        
        let condition = if condition_tokens.is_empty() {
            None
        } else {
            Some(MediaCondition::parse(&condition_tokens)?)
        };
        
        Ok(Self { modifier, media_type, condition })
    }

    pub fn matches(&self, media_features: &MediaFeatures) -> bool {
        if let Some(mt) = &self.media_type {
            if !mt.matches(media_features) {
                return false;
            }
        }
        
        if let Some(cond) = &self.condition {
            if !cond.matches(media_features) {
                return false;
            }
        }
        
        match self.modifier {
            MediaQueryModifier::Not => false,
            MediaQueryModifier::Only => true,
            MediaQueryModifier::None => true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum MediaQueryModifier {
    None,
    Not,
    Only,
}

#[derive(Debug, Clone, PartialEq)]
pub enum MediaType {
    All,
    Print,
    Screen,
    Speech,
    Custom(String),
}

impl MediaType {
    fn from_str(s: &str) -> Self {
        match s.to_lowercase().as_str() {
            "all" => MediaType::All,
            "print" => MediaType::Print,
            "screen" => MediaType::Screen,
            "speech" => MediaType::Speech,
            _ => MediaType::Custom(s.to_string()),
        }
    }

    fn matches(&self, media_features: &MediaFeatures) -> bool {
        match self {
            MediaType::All => true,
            MediaType::Screen => media_features.is_screen,
            MediaType::Print => media_features.is_print,
            MediaType::Speech => media_features.is_speech,
            MediaType::Custom(_) => false,
        }
    }
}

#[derive(Debug, Clone)]
pub enum MediaCondition {
    Not(Box<MediaCondition>),
    And(Vec<MediaCondition>),
    Or(Vec<MediaCondition>),
    Feature(MediaFeature),
    GeneralEnclosed(String, Vec<Token>),
}

impl MediaCondition {
    pub fn parse(tokens: &[Token]) -> Result<Self, String> {
        if tokens.is_empty() {
            return Err("Empty media condition".to_string());
        }
        
        let mut conditions = Vec::new();
        let mut current = Vec::new();
        let mut i = 0;
        
        while i < tokens.len() {
            match &tokens[i].token_type {
                crate::tokenizer::TokenType::Ident(s) if s == "not" && current.is_empty() => {
                    i += 1;
                    let mut nested = Vec::new();
                    while i < tokens.len() {
                        nested.push(tokens[i].clone());
                        i += 1;
                    }
                    return Ok(MediaCondition::Not(Box::new(MediaCondition::parse(&nested)?)));
                }
                crate::tokenizer::TokenType::Ident(s) if s == "and" => {
                    if !current.is_empty() {
                        conditions.push(MediaCondition::parse(&current)?);
                        current.clear();
                    }
                }
                crate::tokenizer::TokenType::Ident(s) if s == "or" => {
                    if !current.is_empty() {
                        conditions.push(MediaCondition::parse(&current)?);
                        current.clear();
                    }
                    return Ok(MediaCondition::Or(conditions));
                }
                _ => current.push(tokens[i].clone()),
            }
            i += 1;
        }
        
        if !current.is_empty() {
            conditions.push(MediaCondition::parse(&current)?);
        }
        
        if conditions.len() == 1 {
            Ok(conditions.into_iter().next().unwrap())
        } else {
            Ok(MediaCondition::And(conditions))
        }
    }

    pub fn matches(&self, media_features: &MediaFeatures) -> bool {
        match self {
            MediaCondition::Not(c) => !c.matches(media_features),
            MediaCondition::And(list) => list.iter().all(|c| c.matches(media_features)),
            MediaCondition::Or(list) => list.iter().any(|c| c.matches(media_features)),
            MediaCondition::Feature(f) => f.matches(media_features),
            MediaCondition::GeneralEnclosed(_, _) => false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct MediaFeature {
    pub name: String,
    pub value: Option<MediaFeatureValue>,
    pub range: Option<MediaFeatureRange>,
}

impl MediaFeature {
    pub fn parse(tokens: &[Token]) -> Result<Self, String> {
        let mut name = String::new();
        let mut value = None;
        let mut range = None;
        let mut i = 0;
        
        while i < tokens.len() {
            match &tokens[i].token_type {
                crate::tokenizer::TokenType::Ident(s) => {
                    if name.is_empty() {
                        name = s.clone();
                    } else if value.is_none() {
                        value = Some(MediaFeatureValue::from_token(&tokens[i])?);
                    }
                }
                crate::tokenizer::TokenType::Delim(c) if *c == ':' => {
                }
                crate::tokenizer::TokenType::Delim(c) if *c == '<' || *c == '>' || *c == '=' => {
                    let mut range_tokens = Vec::new();
                    while i < tokens.len() {
                        range_tokens.push(tokens[i].clone());
                        i += 1;
                    }
                    range = Some(MediaFeatureRange::parse(&range_tokens)?);
                    break;
                }
                _ => {}
            }
            i += 1;
        }
        
        Ok(Self { name, value, range })
    }

    pub fn matches(&self, media_features: &MediaFeatures) -> bool {
        if let Some(range) = &self.range {
            return range.matches(media_features);
        }
        
        if let Some(value) = &self.value {
            return media_features.get_feature(&self.name) == Some(value.clone());
        }
        
        media_features.has_feature(&self.name)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum MediaFeatureValue {
    Length(f32, crate::cascade::LengthUnit),
    Ratio(u32, u32),
    Integer(i32),
    Number(f32),
    Ident(String),
}

impl MediaFeatureValue {
    fn from_token(token: &Token) -> Result<Self, String> {
        match &token.token_type {
            crate::tokenizer::TokenType::Dimension(v, u) => {
                let unit = crate::cascade::LengthUnit::from_str(u);
                Ok(MediaFeatureValue::Length(*v, unit))
            }
            crate::tokenizer::TokenType::Number(v) => Ok(MediaFeatureValue::Number(*v)),
            crate::tokenizer::TokenType::Ident(s) => Ok(MediaFeatureValue::Ident(s.clone())),
            _ => Err("Invalid media feature value".to_string()),
        }
    }
}

#[derive(Debug, Clone)]
pub struct MediaFeatureRange {
    pub left: Option<MediaFeatureValue>,
    pub left_inclusive: bool,
    pub right: Option<MediaFeatureValue>,
    pub right_inclusive: bool,
}

impl MediaFeatureRange {
    pub fn parse(tokens: &[Token]) -> Result<Self, String> {
        Ok(Self {
            left: None,
            left_inclusive: true,
            right: None,
            right_inclusive: true,
        })
    }

    pub fn matches(&self, _media_features: &MediaFeatures) -> bool {
        true
    }
}

#[derive(Debug, Clone, Default)]
pub struct MediaFeatures {
    pub width: Option<f32>,
    pub height: Option<f32>,
    pub device_width: Option<f32>,
    pub device_height: Option<f32>,
    pub orientation: Option<String>,
    pub aspect_ratio: Option<(u32, u32)>,
    pub device_aspect_ratio: Option<(u32, u32)>,
    pub color: Option<u8>,
    pub color_index: Option<u32>,
    pub monochrome: Option<u8>,
    pub resolution: Option<f32>,
    pub scan: Option<String>,
    pub grid: Option<bool>,
    pub is_screen: bool,
    pub is_print: bool,
    pub is_speech: bool,
    pub prefers_color_scheme: Option<String>,
    pub prefers_reduced_motion: Option<bool>,
    pub prefers_contrast: Option<String>,
    pub prefers_reduced_transparency: Option<bool>,
    pub forced_colors: Option<bool>,
    pub light_level: Option<String>,
    pub pointer: Option<String>,
    pub hover: Option<String>,
    pub any_pointer: Option<String>,
    pub any_hover: Option<String>,
    pub update: Option<String>,
    pub overflow_block: Option<String>,
    pub overflow_inline: Option<String>,
    pub script: Option<String>,
}

impl MediaFeatures {
    pub fn get_feature(&self, name: &str) -> Option<MediaFeatureValue> {
        match name {
            "width" => self.width.map(|v| MediaFeatureValue::Length(v, crate::cascade::LengthUnit::Px)),
            "height" => self.height.map(|v| MediaFeatureValue::Length(v, crate::cascade::LengthUnit::Px)),
            "device-width" => self.device_width.map(|v| MediaFeatureValue::Length(v, crate::cascade::LengthUnit::Px)),
            "device-height" => self.device_height.map(|v| MediaFeatureValue::Length(v, crate::cascade::LengthUnit::Px)),
            "orientation" => self.orientation.clone().map(MediaFeatureValue::Ident),
            "aspect-ratio" => self.aspect_ratio.map(|(w, h)| MediaFeatureValue::Ratio(w, h)),
            "device-aspect-ratio" => self.device_aspect_ratio.map(|(w, h)| MediaFeatureValue::Ratio(w, h)),
            "color" => self.color.map(|v| MediaFeatureValue::Integer(v as i32)),
            "color-index" => self.color_index.map(|v| MediaFeatureValue::Integer(v as i32)),
            "monochrome" => self.monochrome.map(|v| MediaFeatureValue::Integer(v as i32)),
            "resolution" => self.resolution.map(|v| MediaFeatureValue::Number(v)),
            "scan" => self.scan.clone().map(MediaFeatureValue::Ident),
            "grid" => self.grid.map(|v| MediaFeatureValue::Integer(v as i32)),
            "prefers-color-scheme" => self.prefers_color_scheme.clone().map(MediaFeatureValue::Ident),
            "prefers-reduced-motion" => self.prefers_reduced_motion.map(|v| MediaFeatureValue::Integer(v as i32)),
            "prefers-contrast" => self.prefers_contrast.clone().map(MediaFeatureValue::Ident),
            "prefers-reduced-transparency" => self.prefers_reduced_transparency.map(|v| MediaFeatureValue::Integer(v as i32)),
            "forced-colors" => self.forced_colors.map(|v| MediaFeatureValue::Integer(v as i32)),
            "light-level" => self.light_level.clone().map(MediaFeatureValue::Ident),
            "pointer" => self.pointer.clone().map(MediaFeatureValue::Ident),
            "hover" => self.hover.clone().map(MediaFeatureValue::Ident),
            "any-pointer" => self.any_pointer.clone().map(MediaFeatureValue::Ident),
            "any-hover" => self.any_hover.clone().map(MediaFeatureValue::Ident),
            "update" => self.update.clone().map(MediaFeatureValue::Ident),
            "overflow-block" => self.overflow_block.clone().map(MediaFeatureValue::Ident),
            "overflow-inline" => self.overflow_inline.clone().map(MediaFeatureValue::Ident),
            "script" => self.script.clone().map(MediaFeatureValue::Ident),
            _ => None,
        }
    }

    pub fn has_feature(&self, name: &str) -> bool {
        self.get_feature(name).is_some()
    }
}