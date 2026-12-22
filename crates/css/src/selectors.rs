use cssparser::{Parser, ParserInput, Token as CssToken};
use selectors::parser::{SelectorImpl, SelectorList as SelectorsSelectorList};
use selectors::matching::ElementSelectorFlags;
use selectors::OpaqueElement;
use smallvec::SmallVec;
use std::fmt;

#[derive(Debug, Clone, PartialEq)]
pub struct Selector {
    pub components: Vec<Component>,
    pub specificity: Specificity,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Component {
    Type(TypeSelector),
    Class(String),
    Id(String),
    Attribute(AttributeSelector),
    PseudoClass(PseudoClass),
    PseudoElement(PseudoElement),
    Combinator(Combinator),
    Universal,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TypeSelector {
    pub namespace: Option<String>,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AttributeSelector {
    pub namespace: Option<String>,
    pub name: String,
    pub operator: AttributeOperator,
    pub value: String,
    pub case_insensitive: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum AttributeOperator {
    Exists,
    Equals,
    Includes,
    DashMatch,
    Prefix,
    Suffix,
    Substring,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Combinator {
    Descendant,
    Child,
    NextSibling,
    SubsequentSibling,
    Column,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Specificity {
    pub a: u32,
    pub b: u32,
    pub c: u32,
}

impl Specificity {
    pub fn new(a: u32, b: u32, c: u32) -> Self {
        Self { a, b, c }
    }

    pub fn zero() -> Self {
        Self::new(0, 0, 0)
    }

    pub fn add(&mut self, other: Specificity) {
        self.a += other.a;
        self.b += other.b;
        self.c += other.c;
    }

    pub fn compare(&self, other: &Specificity) -> std::cmp::Ordering {
        self.a.cmp(&other.a)
            .then(self.b.cmp(&other.b))
            .then(self.c.cmp(&other.c))
    }
}

impl Default for Specificity {
    fn default() -> Self {
        Self::zero()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct SelectorList {
    pub selectors: Vec<Selector>,
}

impl SelectorList {
    pub fn parse(parser: &mut Parser<'_, '_>) -> Result<Self, String> {
        let list = SelectorsSelectorList::parse(parser, &SelectorImplImpl).map_err(|e| e.to_string())?;
        Ok(Self {
            selectors: list.0.into_iter().map(Selector::from_selectors_selector).collect(),
        })
    }
}

impl Selector {
    fn from_selectors_selector(sel: selectors::parser::Selector<SelectorImplImpl>) -> Self {
        let specificity = Specificity::new(sel.specificity().0, sel.specificity().1, sel.specificity().2);
        let components = sel.iter().map(Component::from_selectors_component).collect();
        Self { components, specificity }
    }
}

impl Component {
    fn from_selectors_component(comp: &selectors::parser::Component<SelectorImplImpl>) -> Self {
        match comp {
            selectors::parser::Component::Type(t) => Component::Type(TypeSelector {
                namespace: t.namespace().map(|s| s.to_string()),
                name: t.local_name().to_string(),
            }),
            selectors::parser::Component::Class(c) => Component::Class(c.as_ref().to_string()),
            selectors::parser::Component::Id(id) => Component::Id(id.as_ref().to_string()),
            selectors::parser::Component::Attribute(attr) => Component::Attribute(AttributeSelector {
                namespace: attr.namespace().map(|s| s.to_string()),
                name: attr.local_name().to_string(),
                operator: match attr.operator() {
                    selectors::parser::AttrOperator::Exists => AttributeOperator::Exists,
                    selectors::parser::AttrOperator::Equals => AttributeOperator::Equals,
                    selectors::parser::AttrOperator::Includes => AttributeOperator::Includes,
                    selectors::parser::AttrOperator::DashMatch => AttributeOperator::DashMatch,
                    selectors::parser::AttrOperator::Prefix => AttributeOperator::Prefix,
                    selectors::parser::AttrOperator::Suffix => AttributeOperator::Suffix,
                    selectors::parser::AttrOperator::Substring => AttributeOperator::Substring,
                },
                value: attr.value().to_string(),
                case_insensitive: attr.flags().contains(selectors::parser::AttrFlags::CASE_INSENSITIVE),
            }),
            selectors::parser::Component::PseudoClass(pc) => Component::PseudoClass(PseudoClass::from_selectors_pseudo_class(pc)),
            selectors::parser::Component::PseudoElement(pe) => Component::PseudoElement(PseudoElement::from_selectors_pseudo_element(pe)),
            selectors::parser::Component::Combinator(c) => Component::Combinator(match c {
                selectors::parser::Combinator::Descendant => Combinator::Descendant,
                selectors::parser::Combinator::Child => Combinator::Child,
                selectors::parser::Combinator::NextSibling => Combinator::NextSibling,
                selectors::parser::Combinator::SubsequentSibling => Combinator::SubsequentSibling,
                selectors::parser::Combinator::Column => Combinator::Column,
            }),
            selectors::parser::Component::Universal => Component::Universal,
            _ => Component::Universal,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum PseudoClass {
    Root,
    Empty,
    FirstChild,
    LastChild,
    OnlyChild,
    FirstOfType,
    LastOfType,
    OnlyOfType,
    NthChild(AnPlusB),
    NthLastChild(AnPlusB),
    NthOfType(AnPlusB),
    NthLastOfType(AnPlusB),
    Not(SelectorList),
    Is(SelectorList),
    Where(SelectorList),
    Has(SelectorList),
    Link,
    Visited,
    Hover,
    Active,
    Focus,
    FocusVisible,
    FocusWithin,
    Target,
    Lang(String),
    Enabled,
    Disabled,
    Checked,
    Indeterminate,
    Default,
    Valid,
    Invalid,
    InRange,
    OutOfRange,
    Required,
    Optional,
    ReadOnly,
    ReadWrite,
    PlaceholderShown,
    UserInvalid,
    Custom(String),
}

impl PseudoClass {
    fn from_selectors_pseudo_class(pc: &selectors::parser::PseudoClass<SelectorImplImpl>) -> Self {
        match pc {
            selectors::parser::PseudoClass::Root => PseudoClass::Root,
            selectors::parser::PseudoClass::Empty => PseudoClass::Empty,
            selectors::parser::PseudoClass::FirstChild => PseudoClass::FirstChild,
            selectors::parser::PseudoClass::LastChild => PseudoClass::LastChild,
            selectors::parser::PseudoClass::OnlyChild => PseudoClass::OnlyChild,
            selectors::parser::PseudoClass::FirstOfType => PseudoClass::FirstOfType,
            selectors::parser::PseudoClass::LastOfType => PseudoClass::LastOfType,
            selectors::parser::PseudoClass::OnlyOfType => PseudoClass::OnlyOfType,
            selectors::parser::PseudoClass::NthChild(anb) => PseudoClass::NthChild(AnPlusB::from_selectors_an_plus_b(anb)),
            selectors::parser::PseudoClass::NthLastChild(anb) => PseudoClass::NthLastChild(AnPlusB::from_selectors_an_plus_b(anb)),
            selectors::parser::PseudoClass::NthOfType(anb) => PseudoClass::NthOfType(AnPlusB::from_selectors_an_plus_b(anb)),
            selectors::parser::PseudoClass::NthLastOfType(anb) => PseudoClass::NthLastOfType(AnPlusB::from_selectors_an_plus_b(anb)),
            selectors::parser::PseudoClass::Not(list) => PseudoClass::Not(SelectorList { selectors: list.0.iter().map(Selector::from_selectors_selector).collect() }),
            selectors::parser::PseudoClass::Is(list) => PseudoClass::Is(SelectorList { selectors: list.0.iter().map(Selector::from_selectors_selector).collect() }),
            selectors::parser::PseudoClass::Where(list) => PseudoClass::Where(SelectorList { selectors: list.0.iter().map(Selector::from_selectors_selector).collect() }),
            selectors::parser::PseudoClass::Has(list) => PseudoClass::Has(SelectorList { selectors: list.0.iter().map(Selector::from_selectors_selector).collect() }),
            selectors::parser::PseudoClass::Link => PseudoClass::Link,
            selectors::parser::PseudoClass::Visited => PseudoClass::Visited,
            selectors::parser::PseudoClass::Hover => PseudoClass::Hover,
            selectors::parser::PseudoClass::Active => PseudoClass::Active,
            selectors::parser::PseudoClass::Focus => PseudoClass::Focus,
            selectors::parser::PseudoClass::FocusVisible => PseudoClass::FocusVisible,
            selectors::parser::PseudoClass::FocusWithin => PseudoClass::FocusWithin,
            selectors::parser::PseudoClass::Target => PseudoClass::Target,
            selectors::parser::PseudoClass::Lang(lang) => PseudoClass::Lang(lang.as_ref().to_string()),
            selectors::parser::PseudoClass::Enabled => PseudoClass::Enabled,
            selectors::parser::PseudoClass::Disabled => PseudoClass::Disabled,
            selectors::parser::PseudoClass::Checked => PseudoClass::Checked,
            selectors::parser::PseudoClass::Indeterminate => PseudoClass::Indeterminate,
            selectors::parser::PseudoClass::Default => PseudoClass::Default,
            selectors::parser::PseudoClass::Valid => PseudoClass::Valid,
            selectors::parser::PseudoClass::Invalid => PseudoClass::Invalid,
            selectors::parser::PseudoClass::InRange => PseudoClass::InRange,
            selectors::parser::PseudoClass::OutOfRange => PseudoClass::OutOfRange,
            selectors::parser::PseudoClass::Required => PseudoClass::Required,
            selectors::parser::PseudoClass::Optional => PseudoClass::Optional,
            selectors::parser::PseudoClass::ReadOnly => PseudoClass::ReadOnly,
            selectors::parser::PseudoClass::ReadWrite => PseudoClass::ReadWrite,
            selectors::parser::PseudoClass::PlaceholderShown => PseudoClass::PlaceholderShown,
            selectors::parser::PseudoClass::UserInvalid => PseudoClass::UserInvalid,
            selectors::parser::PseudoClass::Custom(name) => PseudoClass::Custom(name.as_ref().to_string()),
            _ => PseudoClass::Custom(String::new()),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct AnPlusB {
    pub a: i32,
    pub b: i32,
}

impl AnPlusB {
    fn from_selectors_an_plus_b(anb: &selectors::parser::AnPlusB) -> Self {
        Self { a: anb.a, b: anb.b }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum PseudoElement {
    Before,
    After,
    FirstLine,
    FirstLetter,
    Selection,
    Backdrop,
    Marker,
    Placeholder,
    FileSelectorButton,
    Custom(String),
}

impl PseudoElement {
    fn from_selectors_pseudo_element(pe: &selectors::parser::PseudoElement<SelectorImplImpl>) -> Self {
        match pe {
            selectors::parser::PseudoElement::Before => PseudoElement::Before,
            selectors::parser::PseudoElement::After => PseudoElement::After,
            selectors::parser::PseudoElement::FirstLine => PseudoElement::FirstLine,
            selectors::parser::PseudoElement::FirstLetter => PseudoElement::FirstLetter,
            selectors::parser::PseudoElement::Selection => PseudoElement::Selection,
            selectors::parser::PseudoElement::Backdrop => PseudoElement::Backdrop,
            selectors::parser::PseudoElement::Marker => PseudoElement::Marker,
            selectors::parser::PseudoElement::Placeholder => PseudoElement::Placeholder,
            selectors::parser::PseudoElement::FileSelectorButton => PseudoElement::FileSelectorButton,
            selectors::parser::PseudoElement::Custom(name) => PseudoElement::Custom(name.as_ref().to_string()),
            _ => PseudoElement::Custom(String::new()),
        }
    }
}

struct SelectorImplImpl;

impl SelectorImpl for SelectorImplImpl {
    type AttrValue = String;
    type Identifier = String;
    type ClassName = String;
    type LocalName = String;
    type NamespacePrefix = String;
    type NamespaceUrl = String;
    type BorrowedLocalName = String;
    type BorrowedNamespaceUrl = String;
    type NonTSPseudoClass = PseudoClass;
    type PseudoElement = PseudoElement;
    type ExtraMatchingData = ();

    fn get_attr_value(&self, _: &Self::AttrValue) -> &str { "" }
    fn get_class_name(&self, _: &Self::ClassName) -> &str { "" }
    fn get_local_name(&self, _: &Self::LocalName) -> &str { "" }
    fn get_namespace_prefix(&self, _: &Self::NamespacePrefix) -> &str { "" }
    fn get_namespace_url(&self, _: &Self::NamespaceUrl) -> &str { "" }
}