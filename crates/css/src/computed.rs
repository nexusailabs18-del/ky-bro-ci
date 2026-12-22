use crate::cascade::{ComputedValue, CascadeOrigin, Importance};
use crate::properties::{PropertyId, PropertyDefinition, PropertyRegistry};
use crate::selectors::Specificity;
use smallvec::SmallVec;
use std::collections::HashMap;

#[derive(Debug, Clone)]
pub struct ComputedStyle {
    pub values: HashMap<PropertyId, ComputedValue>,
    pub inherited: InheritedProperties,
    pub specified: SpecifiedValues,
    pub parent: Option<Box<ComputedStyle>>,
}

impl ComputedStyle {
    pub fn new() -> Self {
        Self {
            values: HashMap::new(),
            inherited: InheritedProperties::default(),
            specified: SpecifiedValues::default(),
            parent: None,
        }
    }

    pub fn with_parent(parent: ComputedStyle) -> Self {
        let mut style = Self::new();
        style.parent = Some(Box::new(parent));
        style.inherit_from_parent();
        style
    }

    fn inherit_from_parent(&mut self) {
        if let Some(parent) = &self.parent {
            for (prop, value) in &parent.values {
                if prop.is_inherited() {
                    self.values.insert(*prop, value.clone());
                }
            }
        }
    }

    pub fn get(&self, property: PropertyId) -> Option<&ComputedValue> {
        self.values.get(&property).or_else(|| {
            self.parent.as_ref().and_then(|p| p.get(property))
        })
    }

    pub fn set(&mut self, property: PropertyId, value: ComputedValue) {
        self.values.insert(property, value);
    }

    pub fn get_inherited(&self, property: PropertyId) -> Option<&ComputedValue> {
        self.inherited.get(property)
    }
}

impl Default for ComputedStyle {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone, Default)]
pub struct ComputedValues {
    pub values: HashMap<PropertyId, ComputedValue>,
}

impl ComputedValues {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&mut self, property: PropertyId, value: ComputedValue) {
        self.values.insert(property, value);
    }

    pub fn get(&self, property: PropertyId) -> Option<&ComputedValue> {
        self.values.get(&property)
    }
}

#[derive(Debug, Clone)]
pub struct StyleResolver {
    pub registry: PropertyRegistry,
    pub default_style: ComputedStyle,
}

impl StyleResolver {
    pub fn new(registry: PropertyRegistry) -> Self {
        let mut default_style = ComputedStyle::new();
        for (prop, def) in &registry.properties {
            if let Some(initial) = &def.initial_value {
                default_style.set(*prop, initial.clone());
            }
        }
        Self {
            registry,
            default_style,
        }
    }

    pub fn resolve(&self, specified: SpecifiedValues, parent: Option<&ComputedStyle>) -> ComputedStyle {
        let mut computed = if let Some(parent) = parent {
            ComputedStyle::with_parent(parent.clone())
        } else {
            self.default_style.clone()
        };

        for (prop, value) in specified.values {
            if let Some(def) = self.registry.get(prop) {
                let computed_value = self.compute_value(prop, def, value, &computed);
                computed.set(prop, computed_value);
            }
        }

        computed
    }

    fn compute_value(&self, property: PropertyId, def: &PropertyDefinition, value: SpecifiedValue, style: &ComputedStyle) -> ComputedValue {
        match value {
            SpecifiedValue::Computed(v) => v,
            SpecifiedValue::Inherit => {
                if let Some(parent) = &style.parent {
                    parent.get(property).cloned().unwrap_or_else(|| def.initial_value.clone().unwrap_or(ComputedValue::Initial))
                } else {
                    def.initial_value.clone().unwrap_or(ComputedValue::Initial)
                }
            }
            SpecifiedValue::Initial => def.initial_value.clone().unwrap_or(ComputedValue::Initial),
            SpecifiedValue::Unset => {
                if def.inherited {
                    if let Some(parent) = &style.parent {
                        parent.get(property).cloned().unwrap_or_else(|| def.initial_value.clone().unwrap_or(ComputedValue::Initial))
                    } else {
                        def.initial_value.clone().unwrap_or(ComputedValue::Initial)
                    }
                } else {
                    def.initial_value.clone().unwrap_or(ComputedValue::Initial)
                }
            }
            SpecifiedValue::Revert => {
                def.initial_value.clone().unwrap_or(ComputedValue::Initial)
            }
            SpecifiedValue::RevertLayer => {
                def.initial_value.clone().unwrap_or(ComputedValue::Initial)
            }
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct SpecifiedValues {
    pub values: HashMap<PropertyId, SpecifiedValue>,
}

impl SpecifiedValues {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&mut self, property: PropertyId, value: SpecifiedValue) {
        self.values.insert(property, value);
    }
}

#[derive(Debug, Clone)]
pub enum SpecifiedValue {
    Computed(ComputedValue),
    Inherit,
    Initial,
    Unset,
    Revert,
    RevertLayer,
}

#[derive(Debug, Clone, Default)]
pub struct InheritedProperties {
    pub values: HashMap<PropertyId, ComputedValue>,
}

impl InheritedProperties {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&mut self, property: PropertyId, value: ComputedValue) {
        self.values.insert(property, value);
    }

    pub fn get(&self, property: PropertyId) -> Option<&ComputedValue> {
        self.values.get(&property)
    }
}