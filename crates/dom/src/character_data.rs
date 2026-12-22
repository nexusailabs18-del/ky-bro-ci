use crate::node::Node;

pub struct CharacterData;

impl CharacterData {
    pub fn data(node: &Node) -> Option<&str> {
        node.data.as_text()
    }

    pub fn data_mut(node: &mut Node) -> Option<&mut crate::inline_str::InlineStr> {
        node.data.as_text_mut()
    }

    pub fn length(node: &Node) -> usize {
        node.data.as_text().map(|s| s.len()).unwrap_or(0)
    }

    pub fn substring(node: &Node, offset: usize, count: usize) -> Option<String> {
        node.data.as_text().map(|s| s[offset..offset + count.min(s.len() - offset)].to_string())
    }

    pub fn append_data(node: &mut Node, data: &str) {
        if let Some(s) = node.data.as_text_mut() {
            s.push_str(data);
        }
    }

    pub fn insert_data(node: &mut Node, offset: usize, data: &str) {
        if let Some(s) = node.data.as_text_mut() {
            let idx = offset.min(s.len());
            s.insert_str(idx, data);
        }
    }

    pub fn delete_data(node: &mut Node, offset: usize, count: usize) {
        if let Some(s) = node.data.as_text_mut() {
            let start = offset.min(s.len());
            let end = (offset + count).min(s.len());
            s.drain(start..end);
        }
    }

    pub fn replace_data(node: &mut Node, offset: usize, count: usize, data: &str) {
        Self::delete_data(node, offset, count);
        Self::insert_data(node, offset, data);
    }
}