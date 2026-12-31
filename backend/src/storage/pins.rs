//! Weak-reference registry tracking in-flight immutable roots for garbage collection.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};

pub struct PinRegistry<T> {
    roots: Arc<Mutex<HashMap<usize, Weak<T>>>>,
}

impl<T> Clone for PinRegistry<T> {
    fn clone(&self) -> Self {
        Self {
            roots: Arc::clone(&self.roots),
        }
    }
}

impl<T> Default for PinRegistry<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> PinRegistry<T> {
    pub fn new() -> Self {
        Self {
            roots: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn register(&self, value: &Arc<T>) {
        self.roots
            .lock()
            .expect("pin registry lock")
            .insert(Arc::as_ptr(value) as usize, Arc::downgrade(value));
    }

    pub fn live(&self) -> Vec<Arc<T>> {
        let mut registry = self.roots.lock().expect("pin registry lock");
        let live = registry.values().filter_map(Weak::upgrade).collect();
        registry.retain(|_, root| root.strong_count() > 0);
        live
    }
}
