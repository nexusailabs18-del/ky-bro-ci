use cssparser::{Parser, ParserInput, RuleListParser, DeclarationListParser, AtRuleParser as CssAtRuleParser, QualifiedRuleParser, DeclarationParser};
use crate::tokenizer::Token;
use crate::selectors::SelectorList;
use crate::properties::PropertyId;
use smallvec::SmallVec;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ParseError {
    #[error("Unexpected token: {0}")]
    UnexpectedToken(String),
    #[error("Expected {expected}, found {found}")]
    ExpectedToken { expected: String, found: String },
    #[error("Invalid selector: {0}")]
    InvalidSelector(String),
    #[error("Invalid property value: {0}")]
    InvalidPropertyValue(String),
    #[error("Invalid at-rule: {0}")]
    InvalidAtRule(String),
    #[error("EOF")]
    Eof,
}

pub struct CssParser<'i> {
    input: ParserInput<'i>,
}

impl<'i> CssParser<'i> {
    pub fn new(input: &'i str) -> Self {
        Self {
            input: ParserInput::new(input),
        }
    }

    pub fn parse_stylesheet(&mut self) -> Result<Stylesheet, ParseError> {
        let mut parser = Parser::new(&mut self.input);
        let rules = RuleListParser::new_for_stylesheet(&mut parser, StylesheetRuleParser).parse();
        Ok(Stylesheet { rules })
    }

    pub fn parse_rule(&mut self) -> Result<Rule, ParseError> {
        let mut parser = Parser::new(&mut self.input);
        QualifiedRuleParser::parse_rule(&mut parser, RuleParser).map_err(|e| ParseError::UnexpectedToken(e.to_string()))
    }

    pub fn parse_declaration(&mut self) -> Result<Declaration, ParseError> {
        let mut parser = Parser::new(&mut self.input);
        DeclarationListParser::new(&mut parser, DeclarationParserImpl).parse().map_err(|e| ParseError::UnexpectedToken(e.to_string()))
    }
}

pub struct Stylesheet {
    pub rules: Vec<Rule>,
}

#[derive(Debug, Clone)]
pub enum Rule {
    Qualified(QualifiedRule),
    AtRule(AtRule),
}

#[derive(Debug, Clone)]
pub struct QualifiedRule {
    pub prelude: SelectorList,
    pub block: Vec<Declaration>,
}

#[derive(Debug, Clone)]
pub struct AtRule {
    pub name: String,
    pub prelude: Vec<Token>,
    pub block: Option<Vec<Rule>>,
}

#[derive(Debug, Clone)]
pub struct Declaration {
    pub name: String,
    pub value: Vec<Token>,
    pub important: bool,
}

struct StylesheetRuleParser;

impl<'i> QualifiedRuleParser<'i> for StylesheetRuleParser {
    type Prelude = SelectorList;
    type QualifiedRule = Rule;
    type Error = ParseError;

    fn parse_prelude(&mut self, parser: &mut Parser<'i, '_>) -> Result<Self::Prelude, Self::Error> {
        SelectorList::parse(parser).map_err(|e| ParseError::InvalidSelector(e.to_string()))
    }

    fn parse_block(&mut self, prelude: Self::Prelude, parser: &mut Parser<'i, '_>) -> Result<Self::QualifiedRule, Self::Error> {
        let declarations = DeclarationListParser::new(parser, DeclarationParserImpl).parse();
        Ok(Rule::Qualified(QualifiedRule {
            prelude,
            block: declarations,
        }))
    }
}

struct RuleParser;

impl<'i> QualifiedRuleParser<'i> for RuleParser {
    type Prelude = SelectorList;
    type QualifiedRule = Rule;
    type Error = ParseError;

    fn parse_prelude(&mut self, parser: &mut Parser<'i, '_>) -> Result<Self::Prelude, Self::Error> {
        SelectorList::parse(parser).map_err(|e| ParseError::InvalidSelector(e.to_string()))
    }

    fn parse_block(&mut self, prelude: Self::Prelude, parser: &mut Parser<'i, '_>) -> Result<Self::QualifiedRule, Self::Error> {
        let declarations = DeclarationListParser::new(parser, DeclarationParserImpl).parse();
        Ok(Rule::Qualified(QualifiedRule {
            prelude,
            block: declarations,
        }))
    }
}

struct DeclarationParserImpl;

impl<'i> DeclarationParser<'i> for DeclarationParserImpl {
    type Declaration = Declaration;
    type Error = ParseError;

    fn parse_value(&mut self, name: cssparser::CowRcStr<'i>, parser: &mut Parser<'i, '_>) -> Result<Self::Declaration, Self::Error> {
        let mut tokens = Vec::new();
        while let Ok(token) = parser.next() {
            tokens.push(Token::from_css_token(token));
        }
        Ok(Declaration {
            name: name.as_ref().to_string(),
            value: tokens,
            important: false,
        })
    }
}

impl<'i> CssAtRuleParser<'i> for StylesheetRuleParser {
    type AtRule = Rule;
    type Error = ParseError;

    fn parse_at_rule(&mut self, name: cssparser::CowRcStr<'i>, parser: &mut Parser<'i, '_>) -> Result<Self::AtRule, Self::Error> {
        let mut prelude = Vec::new();
        while let Ok(token) = parser.next() {
            prelude.push(Token::from_css_token(token));
        }
        Ok(Rule::AtRule(AtRule {
            name: name.as_ref().to_string(),
            prelude,
            block: None,
        }))
    }
}