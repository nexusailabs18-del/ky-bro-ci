use crate::document::Document;
use crate::node::NodeId;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShadowMode {
    Open,
    Closed,
}

#[derive(Debug, Clone)]
pub struct ShadowRoot {
    pub host: NodeId,
    pub mode: ShadowMode,
    pub delegates_focus: bool,
    pub slot_assignment: SlotAssignment,
}

#[derive(Debug, Clone, Default)]
pub struct SlotAssignment {
    pub slots: Vec<Slot>,
}

#[derive(Debug, Clone)]
pub struct Slot {
    pub name: String,
    pub assigned_nodes: Vec<NodeId>,
}

impl ShadowRoot {
    pub fn new(host: NodeId, mode: ShadowMode) -> Self {
        Self {
            host,
            mode,
            delegates_focus: false,
            slot_assignment: SlotAssignment::default(),
        }
    }

    pub fn attach_shadow(&mut self, doc: &mut Document, host: NodeId) -> NodeId {
        let shadow_host = doc.create_element("shadow-root");
        let flags = doc.arena.flags(shadow_host);
        doc.arena.set_flags(shadow_host, flags | crate::node::NodeFlags::SHADOW_HOST);
        let _ = doc.append_child(host, shadow_host);
        shadow_host
    }

    pub fn assign_slot(&mut self, slot_name: &str, node: NodeId) {
        if let Some(slot) = self.slot_assignment.slots.iter_mut().find(|s| s.name == slot_name) {
            slot.assigned_nodes.push(node);
        } else {
            self.slot_assignment.slots.push(Slot {
                name: slot_name.to_string(),
                assigned_nodes: vec![node],
            });
        }
    }
}