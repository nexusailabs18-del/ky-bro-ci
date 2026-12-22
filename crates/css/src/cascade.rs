use crate::properties::PropertyId;
use crate::selectors::Specificity;
use smallvec::SmallVec;
use std::collections::HashMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CascadeOrigin {
    UserAgent,
    User,
    Author,
    Animation,
    Transition,
}

impl CascadeOrigin {
    pub fn precedence(&self) -> u8 {
        match self {
            CascadeOrigin::Transition => 5,
            CascadeOrigin::Animation => 4,
            CascadeOrigin::Author => 3,
            CascadeOrigin::User => 2,
            CascadeOrigin::UserAgent => 1,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Importance {
    Normal,
    Important,
}

impl Importance {
    pub fn precedence(&self) -> u8 {
        match self {
            Importance::Important => 2,
            Importance::Normal => 1,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Layer {
    pub name: Option<String>,
    pub order: u32,
    pub rules: Vec<LayerRule>,
}

#[derive(Debug, Clone)]
pub struct LayerRule {
    pub selector: crate::selectors::Selector,
    pub declarations: Vec<LayerDeclaration>,
    pub origin: CascadeOrigin,
    pub importance: Importance,
    pub specificity: Specificity,
    pub source_order: u32,
}

#[derive(Debug, Clone)]
pub struct LayerDeclaration {
    pub property: PropertyId,
    pub value: ComputedValue,
    pub important: bool,
}

#[derive(Debug, Clone)]
pub enum ComputedValue {
    Length(f32, LengthUnit),
    Percentage(f32),
    Color(Color),
    Number(f32),
    String(String),
    Url(String),
    Ident(String),
    Function(String, Vec<ComputedValue>),
    Auto,
    None,
    Inherit,
    Initial,
    Unset,
    Revert,
    RevertLayer,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum LengthUnit {
    Px,
    Em,
    Rem,
    Ex,
    Ch,
    Vw,
    Vh,
    Vmin,
    Vmax,
    Cm,
    Mm,
    In,
    Pt,
    Pc,
    Q,
    Cap,
    Ic,
    Lh,
    Rlh,
    Vb,
    Vi,
    Svw,
    Svh,
    Lvw,
    Lvh,
    Dvw,
    Dvh,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Color {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl Color {
    pub fn rgba(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self { r, g, b, a }
    }

    pub fn rgb(r: u8, g: u8, b: u8) -> Self {
        Self::rgba(r, g, b, 255)
    }

    pub fn transparent() -> Self {
        Self::rgba(0, 0, 0, 0)
    }
}

#[derive(Debug, Clone)]
pub struct LayerOrder {
    pub layers: Vec<String>,
    pub anonymous: u32,
}

impl LayerOrder {
    pub fn new() -> Self {
        Self {
            layers: Vec::new(),
            anonymous: 0,
        }
    }

    pub fn add_layer(&mut self, name: String) -> u32 {
        let order = self.layers.len() as u32 + 1;
        self.layers.push(name);
        order
    }

    pub fn get_order(&self, name: &str) -> Option<u32> {
        self.layers.iter().position(|n| n == name).map(|i| i as u32 + 1)
    }
}

impl Default for LayerOrder {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone)]
pub struct Cascade {
    pub layers: Vec<Layer>,
    pub layer_order: LayerOrder,
    pub declarations: Vec<CascadeDeclaration>,
}

#[derive(Debug, Clone)]
pub struct CascadeDeclaration {
    pub property: PropertyId,
    pub value: ComputedValue,
    pub origin: CascadeOrigin,
    pub importance: Importance,
    pub specificity: Specificity,
    pub layer_order: u32,
    pub source_order: u32,
}

impl Cascade {
    pub fn new() -> Self {
        Self {
            layers: Vec::new(),
            layer_order: LayerOrder::new(),
            declarations: Vec::new(),
        }
    }

    pub fn add_declaration(&mut self, decl: CascadeDeclaration) {
        self.declarations.push(decl);
    }

    pub fn add_layer(&mut self, layer: Layer) {
        self.layers.push(layer);
    }

    pub fn compute(&mut self) -> HashMap<PropertyId, ComputedValue> {
        self.declarations.sort_by(|a, b| {
            b.origin.precedence().cmp(&a.origin.precedence())
                .then(b.importance.precedence().cmp(&a.importance.precedence()))
                .then(b.layer_order.cmp(&a.layer_order))
                .then(b.specificity.compare(&a.specificity))
                .then(b.source_order.cmp(&a.source_order))
        });

        let mut result = HashMap::new();
        for decl in &self.declarations {
            if !result.contains_key(&decl.property) {
                result.insert(decl.property, decl.value.clone());
            }
        }
        result
    }
}

impl Default for Cascade {
    fn default() -> Self {
        Self::new()
    }
}