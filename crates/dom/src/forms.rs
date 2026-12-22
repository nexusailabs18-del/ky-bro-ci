use crate::document::Document;
use crate::node::NodeId;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FormControlType {
    Input,
    Textarea,
    Select,
    Button,
    Fieldset,
    Output,
    Label,
    Legend,
    Optgroup,
    Option,
    Datalist,
    Keygen,
    Meter,
    Progress,
}

pub struct FormControl;

impl FormControl {
    pub fn form_owner(doc: &Document, element: NodeId) -> Option<NodeId> {
        let mut current = doc.parent(element);
        while let Some(parent) = current {
            if doc.node(parent).map(|n| n.tag_name() == Some("form")).unwrap_or(false) {
                return Some(parent);
            }
            current = doc.parent(parent);
        }
        None
    }

    pub fn is_form_associated(doc: &Document, element: NodeId) -> bool {
        if let Some(node) = doc.node(element) {
            matches!(node.tag_name(), Some("input" | "textarea" | "select" | "button" | "fieldset" | "output" | "label" | "legend" | "optgroup" | "option" | "datalist" | "keygen" | "meter" | "progress"))
        } else {
            false
        }
    }

    pub fn value(doc: &Document, element: NodeId) -> Option<String> {
        doc.node(element).and_then(|n| n.get_attr("value")).map(|s| s.to_string())
    }

    pub fn set_value(doc: &mut Document, element: NodeId, value: &str) {
        if let Some(node) = doc.node_mut(element) {
            node.set_attr("value", value);
        }
    }

    pub fn check_validity(doc: &Document, element: NodeId) -> bool {
        if let Some(node) = doc.node(element) {
            if node.has_attr("required") {
                if let Some(val) = Self::value(doc, element) {
                    return !val.is_empty();
                }
                return false;
            }
        }
        true
    }

    pub fn submit(form: NodeId, doc: &mut Document) -> Vec<(String, String)> {
        let mut data = Vec::new();
        if let Some(children) = doc.children(form) {
            for &child in children {
                Self::collect_form_data(doc, child, &mut data);
            }
        }
        data
    }

    fn collect_form_data(doc: &Document, element: NodeId, data: &mut Vec<(String, String)>) {
        // KYVELIX-W82A: iterative pre-order walk — the recursive version
        // overflowed the host stack on deeply nested forms.
        let mut stack = vec![element];
        while let Some(cur) = stack.pop() {
            if let Some(node) = doc.node(cur) {
                if let Some(name) = node.get_attr("name") {
                    if let Some(value) = Self::value(doc, cur) {
                        data.push((name.to_string(), value));
                    }
                }
                if let Some(children) = doc.children(cur) {
                    stack.extend(children.iter().rev().copied());
                }
            }
        }
    }
}