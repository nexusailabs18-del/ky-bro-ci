use crate::node::NodeId;
use std::collections::HashMap;
use std::fmt;

pub type EventListener = Box<dyn Fn(&Event) + Send + Sync>;

#[derive(Debug, Clone)]
pub struct Event {
    pub type_: String,
    pub bubbles: bool,
    pub cancelable: bool,
    pub target: Option<NodeId>,
    pub current_target: Option<NodeId>,
    pub event_phase: EventPhase,
    pub default_prevented: bool,
    pub is_trusted: bool,
    pub time_stamp: f64,
    pub(crate) propagation_stopped: bool,
    pub(crate) immediate_propagation_stopped: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventPhase {
    None = 0,
    Capturing = 1,
    AtTarget = 2,
    Bubbling = 3,
}

impl Event {
    pub fn new(type_: &str, bubbles: bool, cancelable: bool) -> Self {
        Self {
            type_: type_.to_string(),
            bubbles,
            cancelable,
            target: None,
            current_target: None,
            event_phase: EventPhase::None,
            default_prevented: false,
            is_trusted: false,
            time_stamp: 0.0,
            propagation_stopped: false,
            immediate_propagation_stopped: false,
        }
    }

    pub fn prevent_default(&mut self) {
        if self.cancelable {
            self.default_prevented = true;
        }
    }

    pub fn stop_propagation(&mut self) {
        self.propagation_stopped = true;
    }

    pub fn stop_immediate_propagation(&mut self) {
        self.immediate_propagation_stopped = true;
        self.propagation_stopped = true;
    }
}

pub struct EventDispatcher {
    listeners: HashMap<(NodeId, String), Vec<(EventListener, bool)>>,
}

impl fmt::Debug for EventDispatcher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EventDispatcher")
            .field("listener_count", &self.listeners.len())
            .finish()
    }
}

impl Default for EventDispatcher {
    fn default() -> Self {
        Self::new()
    }
}

impl EventDispatcher {
    pub fn new() -> Self {
        Self { listeners: HashMap::new() }
    }

    /// KYVELIX-W428A: drop all listeners while retaining map capacity.
    pub fn clear(&mut self) {
        self.listeners.clear();
    }

    pub fn add_listener(&mut self, target: NodeId, event_type: &str, listener: EventListener) {
        self.add_listener_with_options(target, event_type, listener, false);
    }

    pub fn add_listener_with_options(&mut self, target: NodeId, event_type: &str, listener: EventListener, capture: bool) {
        self.listeners.entry((target, event_type.to_string())).or_default().push((listener, capture));
    }

    pub fn remove_listener(&mut self, target: NodeId, event_type: &str) {
        self.listeners.remove(&(target, event_type.to_string()));
    }
}

pub fn dispatch_with_path(dispatcher: &mut EventDispatcher, path: &[NodeId], target: NodeId, mut event: Event) -> bool {
    event.target = Some(target);

    // Capture phase: ancestors only, root -> parent (target excluded).
    // Only listeners registered with capture=true fire.
    event.event_phase = EventPhase::Capturing;
    for &node in path.iter().rev() {
        if node == target { break; }
        event.current_target = Some(node);
        fire_listeners(dispatcher, node, &mut event, Some(true));
        if event.propagation_stopped {
            event.event_phase = EventPhase::None;
            return event.default_prevented;
        }
    }

    // At target: both capture and bubble listeners fire, in registration order.
    event.event_phase = EventPhase::AtTarget;
    event.current_target = Some(target);
    fire_listeners(dispatcher, target, &mut event, None);

    // Bubble phase: parent -> root; only if event.bubbles.
    // Only listeners registered with capture=false fire.
    if event.bubbles && !event.propagation_stopped {
        event.event_phase = EventPhase::Bubbling;
        for &node in path.iter().skip(1) {
            if event.propagation_stopped { break; }
            event.current_target = Some(node);
            fire_listeners(dispatcher, node, &mut event, Some(false));
        }
    }

    event.event_phase = EventPhase::None;
    event.default_prevented
}

/// Fire listeners at one node. `capture_filter`: Some(true) = capture listeners
/// only, Some(false) = bubble listeners only, None = all (at-target).
fn fire_listeners(dispatcher: &EventDispatcher, node: NodeId, event: &mut Event, capture_filter: Option<bool>) {
    if let Some(listeners) = dispatcher.listeners.get(&(node, event.type_.clone())) {
        for (listener, capture) in listeners {
            if event.immediate_propagation_stopped { break; }
            if let Some(want) = capture_filter {
                if *capture != want { continue; }
            }
            listener(event);
        }
    }
}

pub trait EventTarget {
    fn add_event_listener(&mut self, type_: &str, listener: EventListener);
    fn remove_event_listener(&mut self, type_: &str);
    fn dispatch_event(&mut self, event: Event) -> bool;
}

pub mod ui {
    use super::*;
    use crate::node::NodeId;

    #[derive(Debug, Clone)]
    pub struct MouseEvent {
        pub base: Event,
        pub client_x: f64,
        pub client_y: f64,
        pub screen_x: f64,
        pub screen_y: f64,
        pub button: i16,
        pub buttons: u16,
        pub related_target: Option<NodeId>,
    }

    impl MouseEvent {
        pub fn new(type_: &str, client_x: f64, client_y: f64) -> Self {
            Self {
                base: Event::new(type_, true, true),
                client_x,
                client_y,
                screen_x: client_x,
                screen_y: client_y,
                button: 0,
                buttons: 0,
                related_target: None,
            }
        }
    }

    #[derive(Debug, Clone)]
    pub struct KeyboardEvent {
        pub base: Event,
        pub key: String,
        pub code: String,
        pub ctrl_key: bool,
        pub shift_key: bool,
        pub alt_key: bool,
        pub meta_key: bool,
    }

    impl KeyboardEvent {
        pub fn new(type_: &str, key: &str) -> Self {
            Self {
                base: Event::new(type_, true, true),
                key: key.to_string(),
                code: key.to_string(),
                ctrl_key: false,
                shift_key: false,
                alt_key: false,
                meta_key: false,
            }
        }
    }
}