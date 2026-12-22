use crate::cascade::ComputedValue;
use smallvec::SmallVec;
use std::collections::HashMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PropertyId(pub u16);

impl PropertyId {
    pub const fn new(id: u16) -> Self {
        Self(id)
    }

    pub fn is_inherited(&self) -> bool {
        INHERITED_PROPERTIES.contains(&self.0)
    }

    pub fn is_shorthand(&self) -> bool {
        SHORTHAND_PROPERTIES.contains(&self.0)
    }

    pub fn longhands(&self) -> &'static [PropertyId] {
        LONGHAND_MAP.get(&self.0).map(|s| s.as_slice()).unwrap_or(&[])
    }
}

#[derive(Debug, Clone)]
pub struct PropertyDefinition {
    pub id: PropertyId,
    pub name: &'static str,
    pub syntax: &'static str,
    pub inherits: bool,
    pub initial_value: Option<ComputedValue>,
    pub applies_to: AppliesTo,
    pub animation_type: AnimationType,
    pub canonical_order: CanonicalOrder,
}

impl PropertyDefinition {
    pub fn new(id: PropertyId, name: &'static str, syntax: &'static str, inherits: bool, initial_value: Option<ComputedValue>) -> Self {
        Self {
            id,
            name,
            syntax,
            inherits,
            initial_value,
            applies_to: AppliesTo::All,
            animation_type: AnimationType::Discrete,
            canonical_order: CanonicalOrder::PerGrammar,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum AppliesTo {
    All,
    Block,
    Inline,
    Table,
    Replaced,
    NonReplaced,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum AnimationType {
    Discrete,
    Computed,
    Length,
    Percentage,
    Color,
    Number,
    TransformList,
    ShadowList,
    Gradient,
    Image,
    Position,
    Custom(String),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum CanonicalOrder {
    PerGrammar,
    Alphabetical,
    LonghandsFirst,
}

#[derive(Debug, Clone)]
pub struct PropertyRegistry {
    pub properties: HashMap<PropertyId, PropertyDefinition>,
    pub by_name: HashMap<String, PropertyId>,
    pub shorthands: HashMap<PropertyId, Vec<PropertyId>>,
}

impl PropertyRegistry {
    pub fn new() -> Self {
        let mut registry = Self {
            properties: HashMap::new(),
            by_name: HashMap::new(),
            shorthands: HashMap::new(),
        };
        registry.register_standard_properties();
        registry
    }

    fn register_standard_properties(&mut self) {
        macro_rules! prop {
            ($id:expr, $name:expr, $syntax:expr, $inherits:expr, $initial:expr) => {
                let pid = PropertyId::new($id);
                let def = PropertyDefinition::new(pid, $name, $syntax, $inherits, $initial);
                self.by_name.insert($name.to_string(), pid);
                self.properties.insert(pid, def);
            };
        }

        prop!(1, "color", "<color>", true, Some(ComputedValue::Color(crate::cascade::Color::rgb(0, 0, 0))));
        prop!(2, "background-color", "<color>", false, Some(ComputedValue::Color(crate::cascade::Color::transparent())));
        prop!(3, "background-image", "<bg-image>#", false, Some(ComputedValue::None));
        prop!(4, "background-repeat", "<repeat-style>#", false, Some(ComputedValue::Ident("repeat".to_string())));
        prop!(5, "background-position", "<bg-position>#", false, Some(ComputedValue::Ident("0% 0%".to_string())));
        prop!(6, "background-size", "<bg-size>#", false, Some(ComputedValue::Ident("auto".to_string())));
        prop!(7, "background-attachment", "<attachment>#", false, Some(ComputedValue::Ident("scroll".to_string())));
        prop!(8, "background-origin", "<box>#", false, Some(ComputedValue::Ident("padding-box".to_string())));
        prop!(9, "background-clip", "<box>#", false, Some(ComputedValue::Ident("border-box".to_string())));
        prop!(10, "background", "<bg-layer>#, <final-bg-layer>?", false, None);

        prop!(11, "font-family", "<family-name>#", true, Some(ComputedValue::Ident("serif".to_string())));
        prop!(12, "font-size", "<absolute-size> | <relative-size> | <length-percentage>", true, Some(ComputedValue::Ident("medium".to_string())));
        prop!(13, "font-weight", "<font-weight-absolute> | bolder | lighter", true, Some(ComputedValue::Number(400.0)));
        prop!(14, "font-style", "normal | italic | oblique", true, Some(ComputedValue::Ident("normal".to_string())));
        prop!(15, "font-stretch", "<font-stretch-absolute>", true, Some(ComputedValue::Ident("normal".to_string())));
        prop!(16, "font-variant", "<font-variant>", true, Some(ComputedValue::Ident("normal".to_string())));
        prop!(17, "font", "<font-style> || <font-variant> || <font-weight> || <font-stretch> || <font-size> [ / <line-height> ]? || <font-family>", true, None);

        prop!(18, "width", "<length-percentage> | auto", false, Some(ComputedValue::Ident("auto".to_string())));
        prop!(19, "height", "<length-percentage> | auto", false, Some(ComputedValue::Ident("auto".to_string())));
        prop!(20, "min-width", "<length-percentage> | auto", false, Some(ComputedValue::Ident("auto".to_string())));
        prop!(21, "min-height", "<length-percentage> | auto", false, Some(ComputedValue::Ident("auto".to_string())));
        prop!(22, "max-width", "<length-percentage> | none", false, Some(ComputedValue::Ident("none".to_string())));
        prop!(23, "max-height", "<length-percentage> | none", false, Some(ComputedValue::Ident("none".to_string())));

        prop!(24, "margin-top", "<length-percentage> | auto", false, Some(ComputedValue::Length(0.0, crate::cascade::LengthUnit::Px)));
        prop!(25, "margin-right", "<length-percentage> | auto", false, Some(ComputedValue::Length(0.0, crate::cascade::LengthUnit::Px)));
        prop!(26, "margin-bottom", "<length-percentage> | auto", false, Some(ComputedValue::Length(0.0, crate::cascade::LengthUnit::Px)));
        prop!(27, "margin-left", "<length-percentage> | auto", false, Some(ComputedValue::Length(0.0, crate::cascade::LengthUnit::Px)));
        prop!(28, "margin", "<length-percentage> | auto{1,4}", false, None);

        prop!(29, "padding-top", "<length-percentage>", false, Some(ComputedValue::Length(0.0, crate::cascade::LengthUnit::Px)));
        prop!(30, "padding-right", "<length-percentage>", false, Some(ComputedValue::Length(0.0, crate::cascade::LengthUnit::Px)));
        prop!(31, "padding-bottom", "<length-percentage>", false, Some(ComputedValue::Length(0.0, crate::cascade::LengthUnit::Px)));
        prop!(32, "padding-left", "<length-percentage>", false, Some(ComputedValue::Length(0.0, crate::cascade::LengthUnit::Px)));
        prop!(33, "padding", "<length-percentage>{1,4}", false, None);

        prop!(34, "border-top-width", "<line-width>", false, Some(ComputedValue::Ident("medium".to_string())));
        prop!(35, "border-right-width", "<line-width>", false, Some(ComputedValue::Ident("medium".to_string())));
        prop!(36, "border-bottom-width", "<line-width>", false, Some(ComputedValue::Ident("medium".to_string())));
        prop!(37, "border-left-width", "<line-width>", false, Some(ComputedValue::Ident("medium".to_string())));
        prop!(38, "border-width", "<line-width>{1,4}", false, None);

        prop!(39, "border-top-style", "<line-style>", false, Some(ComputedValue::Ident("none".to_string())));
        prop!(40, "border-right-style", "<line-style>", false, Some(ComputedValue::Ident("none".to_string())));
        prop!(41, "border-bottom-style", "<line-style>", false, Some(ComputedValue::Ident("none".to_string())));
        prop!(42, "border-left-style", "<line-style>", false, Some(ComputedValue::Ident("none".to_string())));
        prop!(43, "border-style", "<line-style>{1,4}", false, None);

        prop!(44, "border-top-color", "<color>", false, Some(ComputedValue::Color(crate::cascade::Color::rgb(0, 0, 0))));
        prop!(45, "border-right-color", "<color>", false, Some(ComputedValue::Color(crate::cascade::Color::rgb(0, 0, 0))));
        prop!(46, "border-bottom-color", "<color>", false, Some(ComputedValue::Color(crate::cascade::Color::rgb(0, 0, 0))));
        prop!(47, "border-left-color", "<color>", false, Some(ComputedValue::Color(crate::cascade::Color::rgb(0, 0, 0))));
        prop!(48, "border-color", "<color>{1,4}", false, None);

        prop!(49, "border-top", "<line-width> || <line-style> || <color>", false, None);
        prop!(50, "border-right", "<line-width> || <line-style> || <color>", false, None);
        prop!(51, "border-bottom", "<line-width> || <line-style> || <color>", false, None);
        prop!(52, "border-left", "<line-width> || <line-style> || <color>", false, None);
        prop!(53, "border", "<line-width> || <line-style> || <color>", false, None);

        prop!(54, "display", "<display-outside> || <display-inside> || <display-listitem> || <display-internal> || <display-box> || <display-legacy>", false, Some(ComputedValue::Ident("inline".to_string())));
        prop!(55, "position", "static | relative | absolute | fixed | sticky", false, Some(ComputedValue::Ident("static".to_string())));
        prop!(56, "top", "<length-percentage> | auto", false, Some(ComputedValue::Ident("auto".to_string())));
        prop!(57, "right", "<length-percentage> | auto", false, Some(ComputedValue::Ident("auto".to_string())));
        prop!(58, "bottom", "<length-percentage> | auto", false, Some(ComputedValue::Ident("auto".to_string())));
        prop!(59, "left", "<length-percentage> | auto", false, Some(ComputedValue::Ident("auto".to_string())));
        prop!(60, "z-index", "<integer> | auto", false, Some(ComputedValue::Ident("auto".to_string())));

        prop!(61, "flex-direction", "row | row-reverse | column | column-reverse", false, Some(ComputedValue::Ident("row".to_string())));
        prop!(62, "flex-wrap", "nowrap | wrap | wrap-reverse", false, Some(ComputedValue::Ident("nowrap".to_string())));
        prop!(63, "flex-flow", "<flex-direction> || <flex-wrap>", false, None);
        prop!(64, "justify-content", "normal | <content-distribution> | <overflow-position>? [ <content-position> | left | right ]", false, Some(ComputedValue::Ident("normal".to_string())));
        prop!(65, "align-items", "normal | stretch | <baseline-position> | [ <overflow-position>? <self-position> ]", false, Some(ComputedValue::Ident("normal".to_string())));
        prop!(66, "align-content", "normal | <baseline-position> | <content-distribution> | <overflow-position>? <content-position>", false, Some(ComputedValue::Ident("normal".to_string())));
        prop!(67, "flex-grow", "<number>", false, Some(ComputedValue::Number(0.0)));
        prop!(68, "flex-shrink", "<number>", false, Some(ComputedValue::Number(1.0)));
        prop!(69, "flex-basis", "<length-percentage> | auto", false, Some(ComputedValue::Ident("auto".to_string())));
        prop!(70, "flex", "none | [ <flex-grow> <flex-shrink>? || <flex-basis> ]", false, None);

        prop!(71, "grid-template-columns", "none | <track-list> | <auto-track-list>", false, Some(ComputedValue::Ident("none".to_string())));
        prop!(72, "grid-template-rows", "none | <track-list> | <auto-track-list>", false, Some(ComputedValue::Ident("none".to_string())));
        prop!(73, "grid-template-areas", "none | <string>+", false, Some(ComputedValue::Ident("none".to_string())));
        prop!(74, "grid-template", "none | [ <grid-template-rows> / <grid-template-columns> ] | [ <line-names>? <string> <track-size>? <line-names>? ]+ [ / <explicit-track-list> ]?", false, None);
        prop!(75, "grid-column-start", "<grid-line>", false, Some(ComputedValue::Ident("auto".to_string())));
        prop!(76, "grid-column-end", "<grid-line>", false, Some(ComputedValue::Ident("auto".to_string())));
        prop!(77, "grid-row-start", "<grid-line>", false, Some(ComputedValue::Ident("auto".to_string())));
        prop!(78, "grid-row-end", "<grid-line>", false, Some(ComputedValue::Ident("auto".to_string())));
        prop!(79, "grid-column", "<grid-line> [ / <grid-line> ]?", false, None);
        prop!(80, "grid-row", "<grid-line> [ / <grid-line> ]?", false, None);
        prop!(81, "grid-area", "<grid-line> [ / <grid-line> ]{0,3}", false, None);

        prop!(82, "opacity", "<alpha-value>", false, Some(ComputedValue::Number(1.0)));
        prop!(83, "transform", "none | <transform-list>", false, Some(ComputedValue::Ident("none".to_string())));
        prop!(84, "transform-origin", "<transform-origin>", false, Some(ComputedValue::Ident("50% 50%".to_string())));
        prop!(85, "transition", "<single-transition>#", false, Some(ComputedValue::Ident("none".to_string())));
        prop!(86, "animation", "<single-animation>#", false, Some(ComputedValue::Ident("none".to_string())));

        self.register_shorthands();
    }

    fn register_shorthands(&mut self) {
        self.shorthands.insert(PropertyId::new(10), vec![
            PropertyId::new(3), PropertyId::new(4), PropertyId::new(5),
            PropertyId::new(6), PropertyId::new(7), PropertyId::new(8), PropertyId::new(9),
        ]);
        self.shorthands.insert(PropertyId::new(17), vec![
            PropertyId::new(11), PropertyId::new(12), PropertyId::new(13),
            PropertyId::new(14), PropertyId::new(15), PropertyId::new(16),
        ]);
        self.shorthands.insert(PropertyId::new(28), vec![
            PropertyId::new(24), PropertyId::new(25), PropertyId::new(26), PropertyId::new(27),
        ]);
        self.shorthands.insert(PropertyId::new(33), vec![
            PropertyId::new(29), PropertyId::new(30), PropertyId::new(31), PropertyId::new(32),
        ]);
        self.shorthands.insert(PropertyId::new(38), vec![
            PropertyId::new(34), PropertyId::new(35), PropertyId::new(36), PropertyId::new(37),
        ]);
        self.shorthands.insert(PropertyId::new(43), vec![
            PropertyId::new(39), PropertyId::new(40), PropertyId::new(41), PropertyId::new(42),
        ]);
        self.shorthands.insert(PropertyId::new(48), vec![
            PropertyId::new(44), PropertyId::new(45), PropertyId::new(46), PropertyId::new(47),
        ]);
        self.shorthands.insert(PropertyId::new(53), vec![
            PropertyId::new(49), PropertyId::new(50), PropertyId::new(51), PropertyId::new(52),
        ]);
        self.shorthands.insert(PropertyId::new(63), vec![
            PropertyId::new(61), PropertyId::new(62),
        ]);
        self.shorthands.insert(PropertyId::new(70), vec![
            PropertyId::new(67), PropertyId::new(68), PropertyId::new(69),
        ]);
        self.shorthands.insert(PropertyId::new(74), vec![
            PropertyId::new(71), PropertyId::new(72), PropertyId::new(73),
        ]);
        self.shorthands.insert(PropertyId::new(79), vec![
            PropertyId::new(75), PropertyId::new(76),
        ]);
        self.shorthands.insert(PropertyId::new(80), vec![
            PropertyId::new(77), PropertyId::new(78),
        ]);
        self.shorthands.insert(PropertyId::new(81), vec![
            PropertyId::new(75), PropertyId::new(76), PropertyId::new(77), PropertyId::new(78),
        ]);
    }

    pub fn get(&self, id: PropertyId) -> Option<&PropertyDefinition> {
        self.properties.get(&id)
    }

    pub fn get_by_name(&self, name: &str) -> Option<PropertyId> {
        self.by_name.get(name).copied()
    }

    pub fn get_shorthands(&self, id: PropertyId) -> Option<&Vec<PropertyId>> {
        self.shorthands.get(&id)
    }
}

impl Default for PropertyRegistry {
    fn default() -> Self {
        Self::new()
    }
}

pub type LonghandId = PropertyId;
pub type ShorthandId = PropertyId;

const INHERITED_PROPERTIES: &[u16] = &[
    1, 11, 12, 13, 14, 15, 16,
];

const SHORTHAND_PROPERTIES: &[u16] = &[
    10, 17, 28, 33, 38, 43, 48, 53, 63, 70, 74, 79, 80, 81,
];

const LONGHAND_MAP: phf::Map<u16, &'static [PropertyId]> = phf::phf_map! {
    10u16 => &[PropertyId::new(3), PropertyId::new(4), PropertyId::new(5), PropertyId::new(6), PropertyId::new(7), PropertyId::new(8), PropertyId::new(9)],
    17u16 => &[PropertyId::new(11), PropertyId::new(12), PropertyId::new(13), PropertyId::new(14), PropertyId::new(15), PropertyId::new(16)],
    28u16 => &[PropertyId::new(24), PropertyId::new(25), PropertyId::new(26), PropertyId::new(27)],
    33u16 => &[PropertyId::new(29), PropertyId::new(30), PropertyId::new(31), PropertyId::new(32)],
    38u16 => &[PropertyId::new(34), PropertyId::new(35), PropertyId::new(36), PropertyId::new(37)],
    43u16 => &[PropertyId::new(39), PropertyId::new(40), PropertyId::new(41), PropertyId::new(42)],
    48u16 => &[PropertyId::new(44), PropertyId::new(45), PropertyId::new(46), PropertyId::new(47)],
    53u16 => &[PropertyId::new(49), PropertyId::new(50), PropertyId::new(51), PropertyId::new(52)],
    63u16 => &[PropertyId::new(61), PropertyId::new(62)],
    70u16 => &[PropertyId::new(67), PropertyId::new(68), PropertyId::new(69)],
    74u16 => &[PropertyId::new(71), PropertyId::new(72), PropertyId::new(73)],
    79u16 => &[PropertyId::new(75), PropertyId::new(76)],
    80u16 => &[PropertyId::new(77), PropertyId::new(78)],
    81u16 => &[PropertyId::new(75), PropertyId::new(76), PropertyId::new(77), PropertyId::new(78)],
};