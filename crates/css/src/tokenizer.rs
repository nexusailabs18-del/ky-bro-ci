use cssparser::{Parser, ParserInput, Token as CssToken, TokenSerializationType};
use smallvec::SmallVec;
use std::fmt;

#[derive(Debug, Clone)]
pub struct CssTokenizer {
    input: ParserInput,
}

impl CssTokenizer {
    pub fn new(input: &str) -> Self {
        Self {
            input: ParserInput::new(input),
        }
    }

    pub fn tokenize(&mut self) -> Vec<Token> {
        let mut tokens = Vec::new();
        let mut parser = Parser::new(&mut self.input);
        while let Ok(token) = parser.next() {
            tokens.push(Token::from_css_token(token));
        }
        tokens
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum TokenType {
    Ident(String),
    AtKeyword(String),
    Hash(String),
    String(String),
    BadString(String),
    Url(String),
    BadUrl(String),
    Delim(char),
    Number(f64),
    Percentage(f64),
    Dimension(f64, String),
    Whitespace,
    CDO,
    CDC,
    Colon,
    Semicolon,
    Comma,
    LeftParenthesis,
    RightParenthesis,
    LeftBracket,
    RightBracket,
    LeftBrace,
    RightBrace,
    Function(String),
    BadFunction(String),
    EOF,
}

#[derive(Debug, Clone)]
pub struct Token {
    pub token_type: TokenType,
    pub span: (usize, usize),
}

impl Token {
    fn from_css_token(token: CssToken) -> Self {
        let token_type = match token {
            CssToken::Ident(ident) => TokenType::Ident(ident.as_ref().to_string()),
            CssToken::AtKeyword(keyword) => TokenType::AtKeyword(keyword.as_ref().to_string()),
            CssToken::Hash(hash) => TokenType::Hash(hash.as_ref().to_string()),
            CssToken::String(string) => TokenType::String(string.as_ref().to_string()),
            CssToken::BadString(string) => TokenType::BadString(string.as_ref().to_string()),
            CssToken::Url(url) => TokenType::Url(url.as_ref().to_string()),
            CssToken::BadUrl(url) => TokenType::BadUrl(url.as_ref().to_string()),
            CssToken::Delim(delim) => TokenType::Delim(delim),
            CssToken::Number { value, .. } => TokenType::Number(value),
            CssToken::Percentage { value, .. } => TokenType::Percentage(value),
            CssToken::Dimension { value, unit, .. } => TokenType::Dimension(value, unit.as_ref().to_string()),
            CssToken::Whitespace => TokenType::Whitespace,
            CssToken::CDO => TokenType::CDO,
            CssToken::CDC => TokenType::CDC,
            CssToken::Colon => TokenType::Colon,
            CssToken::Semicolon => TokenType::Semicolon,
            CssToken::Comma => TokenType::Comma,
            CssToken::LeftParenthesis => TokenType::LeftParenthesis,
            CssToken::RightParenthesis => TokenType::RightParenthesis,
            CssToken::LeftBracket => TokenType::LeftBracket,
            CssToken::RightBracket => TokenType::RightBracket,
            CssToken::LeftBrace => TokenType::LeftBrace,
            CssToken::RightBrace => TokenType::RightBrace,
            CssToken::Function(name) => TokenType::Function(name.as_ref().to_string()),
            CssToken::BadFunction(name) => TokenType::BadFunction(name.as_ref().to_string()),
            CssToken::EOF => TokenType::EOF,
            _ => TokenType::Ident(String::new()),
        };
        Self {
            token_type,
            span: (0, 0),
        }
    }
}

impl fmt::Display for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.token_type {
            TokenType::Ident(s) => write!(f, "{}", s),
            TokenType::AtKeyword(s) => write!(f, "@{}", s),
            TokenType::Hash(s) => write!(f, "#{}", s),
            TokenType::String(s) => write!(f, "\"{}\"", s),
            TokenType::Url(s) => write!(f, "url({})", s),
            TokenType::Delim(c) => write!(f, "{}", c),
            TokenType::Number(n) => write!(f, "{}", n),
            TokenType::Percentage(n) => write!(f, "{}%", n),
            TokenType::Dimension(n, u) => write!(f, "{}{}", n, u),
            TokenType::Function(n) => write!(f, "{}()", n),
            _ => write!(f, "{:?}", self.token_type),
        }
    }
}