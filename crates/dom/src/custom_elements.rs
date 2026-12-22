use crate::document::Document;
use crate::node::NodeId;

#[derive(Debug, Clone)]
pub struct CustomElementDefinition {
    pub name: String,
    pub constructor: String,
    pub extends: Option<String>,
    pub observed_attributes: Vec<String>,
    pub disabled: bool,
}

#[derive(Debug, Default)]
pub struct CustomElementRegistry {
    definitions: std::collections::HashMap<String, CustomElementDefinition>,
    upgrade_queue: Vec<UpgradeEntry>,
}

#[derive(Debug, Clone)]
struct UpgradeEntry {
    element: NodeId,
    _definition_name: String,
}

impl CustomElementRegistry {
    pub fn new() -> Self {
        Self {
            definitions: std::collections::HashMap::new(),
            upgrade_queue: Vec::new(),
        }
    }

    pub fn define(&mut self, name: &str, definition: CustomElementDefinition) -> Result<(), CustomElementError> {
        if self.definitions.contains_key(name) {
            return Err(CustomElementError::AlreadyDefined);
        }
        if !name.contains('-') {
            return Err(CustomElementError::InvalidName);
        }
        self.definitions.insert(name.to_string(), definition);
        Ok(())
    }

    pub fn get(&self, name: &str) -> Option<&CustomElementDefinition> {
        self.definitions.get(name)
    }

    pub fn upgrade(&mut self, doc: &mut Document, element: NodeId) {
        if let Some(node) = doc.node(element) {
            if let Some(tag) = node.tag_name() {
                if self.definitions.get(tag).is_some() {
                    let flags = doc.arena.flags(element);
                    doc.arena.set_flags(element, flags | crate::node::NodeFlags::CUSTOM_ELEMENT);
                }
            }
        }
    }

    pub fn enqueue_upgrade(&mut self, element: NodeId, definition_name: String) {
        self.upgrade_queue.push(UpgradeEntry { element, _definition_name: definition_name });
    }

    pub fn process_upgrades(&mut self, doc: &mut Document) {
        let queue = std::mem::take(&mut self.upgrade_queue);
        for entry in queue {
            self.upgrade(doc, entry.element);
        }
    }

    /// KYVELIX-W466A: number of queued upgrade candidates.
    pub fn pending_upgrade_count(&self) -> usize {
        self.upgrade_queue.len()
    }

    /// KYVELIX-W466A: drain the upgrade queue (element, definition name).
    pub fn take_upgrade_queue(&mut self) -> Vec<(NodeId, String)> {
        std::mem::take(&mut self.upgrade_queue)
            .into_iter()
            .map(|e| (e.element, e._definition_name))
            .collect()
    }

    /// KYVELIX-W466A: reset definitions and pending upgrades (navigation).
    pub fn clear(&mut self) {
        self.definitions.clear();
        self.upgrade_queue.clear();
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CustomElementError {
    #[error("Custom element already defined")]
    AlreadyDefined,
    #[error("Invalid custom element name")]
    InvalidName,
}