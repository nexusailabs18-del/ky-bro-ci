//! ES Module support for QuickJS-NG (M10).
//!
//! Implements module loading, import maps, and module graph resolution.
//! Uses QuickJS-NG's native JS_EVAL_TYPE_MODULE when available.

use std::collections::HashMap;
use std::ffi::CString;
use std::path::Path;
use std::ptr::NonNull;
use std::sync::{Arc, Mutex};

use crate::context::Context;
use crate::ffi;
use crate::value::JsValue;
use url::Url;

/// Module specifier resolution result.
#[derive(Debug, Clone)]
pub struct ResolvedModule {
    pub url: String,
    pub source: String,
}

/// Import map entry.
#[derive(Debug, Clone)]
pub struct ImportMapEntry {
    pub specifier: String,
    pub url: String,
}

/// Import map for module specifier resolution.
#[derive(Debug, Clone, Default)]
pub struct ImportMap {
    pub imports: HashMap<String, String>,
    pub scopes: HashMap<String, HashMap<String, String>>,
    pub integrity: HashMap<String, String>,
}

impl ImportMap {
    pub fn new() -> Self {
        Self::default()
    }

    /// Parse import map from JSON.
    pub fn parse(json: &str) -> Result<Self, String> {
        let value: serde_json::Value = serde_json::from_str(json)
            .map_err(|e| format!("invalid import map JSON: {}", e))?;

        let mut map = Self::new();

        if let Some(imports) = value.get("imports").and_then(|v| v.as_object()) {
            for (k, v) in imports {
                if let Some(url) = v.as_str() {
                    map.imports.insert(k.clone(), url.to_string());
                }
            }
        }

        if let Some(scopes) = value.get("scopes").and_then(|v| v.as_object()) {
            for (scope, scope_imports) in scopes {
                if let Some(scope_map) = scope_imports.as_object() {
                    let mut inner = HashMap::new();
                    for (k, v) in scope_map {
                        if let Some(url) = v.as_str() {
                            inner.insert(k.clone(), url.to_string());
                        }
                    }
                    map.scopes.insert(scope.clone(), inner);
                }
            }
        }

        if let Some(integrity) = value.get("integrity").and_then(|v| v.as_object()) {
            for (k, v) in integrity {
                if let Some(hash) = v.as_str() {
                    map.integrity.insert(k.clone(), hash.to_string());
                }
            }
        }

        Ok(map)
    }

    /// Resolve a module specifier using the import map.
    pub fn resolve(&self, specifier: &str, referrer: &str) -> Option<String> {
        // Check scopes first (most specific match)
        for (scope, scope_map) in &self.scopes {
            if referrer.starts_with(scope) {
                if let Some(resolved) = scope_map.get(specifier) {
                    return Some(resolved.clone());
                }
                // Check for trailing slash patterns (e.g., "react/" matches "react/hooks")
                for (pattern, url) in scope_map {
                    if pattern.ends_with('/') {
                        if specifier.starts_with(pattern) {
                            let suffix = &specifier[pattern.len()..];
                            return Some(format!("{}{}", url, suffix));
                        }
                    }
                }
            }
        }

        // Check imports
        if let Some(resolved) = self.imports.get(specifier) {
            return Some(resolved.clone());
        }

        // Check for trailing slash patterns in imports (e.g., "react/" matches "react/hooks")
        for (pattern, url) in &self.imports {
            if pattern.ends_with('/') {
                if specifier.starts_with(pattern) {
                    let suffix = &specifier[pattern.len()..];
                    return Some(format!("{}{}", url, suffix));
                }
            }
        }

        None
    }

    /// Get integrity hash for a specifier.
    pub fn get_integrity(&self, specifier: &str) -> Option<&String> {
        self.integrity.get(specifier)
    }
}

/// Module record in the module graph.
#[derive(Debug)]
pub struct ModuleRecord {
    pub url: String,
    pub source: String,
    pub dependencies: Vec<String>, // Resolved dependency URLs
    pub status: ModuleStatus,
    pub namespace: Option<JsValue>, // Module namespace object
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModuleStatus {
    Uninstantiated,
    Instantiating,
    Instantiated,
    Evaluating,
    Evaluated,
    Errored,
}

/// Module loader trait for custom resolution.
pub trait ModuleLoader: Send + Sync {
    /// Load a module by URL. Returns (source, resolved_url).
    fn load(&self, url: &str) -> Result<(String, String), String>;
}

/// Default file-based module loader.
pub struct FileModuleLoader {
    pub base_dir: String,
}

impl FileModuleLoader {
    pub fn new(base_dir: impl Into<String>) -> Self {
        Self { base_dir: base_dir.into() }
    }
}

impl ModuleLoader for FileModuleLoader {
    fn load(&self, url: &str) -> Result<(String, String), String> {
        let resolved = if url.starts_with("file://") {
            url.to_string()
        } else if url.starts_with('/') {
            format!("file://{}", url)
        } else {
            format!("file://{}/{}", self.base_dir.trim_end_matches('/'), url)
        };

        let path_str = resolved.strip_prefix("file://").unwrap_or(&resolved);
        let path = Path::new(path_str);
        let source = std::fs::read_to_string(path)
            .map_err(|e| format!("failed to read module {}: {}", resolved, e))?;

        Ok((source, resolved))
    }
}



/// Module graph for dependency resolution and evaluation order.
pub struct ModuleGraph {
    modules: HashMap<String, ModuleRecord>,
    loader: Arc<dyn ModuleLoader>,
    import_map: ImportMap,
    evaluating: HashMap<String, ()>, // Cycle detection
}

impl ModuleGraph {
    pub fn new(loader: Arc<dyn ModuleLoader>) -> Self {
        Self {
            modules: HashMap::new(),
            loader,
            import_map: ImportMap::new(),
            evaluating: HashMap::new(),
        }
    }

    pub fn with_import_map(mut self, import_map: ImportMap) -> Self {
        self.import_map = import_map;
        self
    }

    /// Load and instantiate a module and its dependencies.
    pub fn load_module(&mut self, specifier: &str, referrer: &str) -> Result<String, String> {
        let resolved_url = self.resolve_specifier(specifier, referrer)?;
        self.load_module_internal(&resolved_url, referrer)?;
        Ok(resolved_url)
    }

    fn resolve_specifier(&self, specifier: &str, referrer: &str) -> Result<String, String> {
        // Try import map first
        if let Some(resolved) = self.import_map.resolve(specifier, referrer) {
            return Ok(resolved);
        }

        // Relative specifier resolution
        if specifier.starts_with("./") || specifier.starts_with("../") || specifier.starts_with("/") {
            let base = Url::parse(referrer).map_err(|e| e.to_string())?;
            let resolved = base.join(specifier).map_err(|e| e.to_string())?;
            return Ok(resolved.to_string());
        }

        // Absolute URL
        if specifier.starts_with("http://") || specifier.starts_with("https://") || specifier.starts_with("file://") {
            return Ok(specifier.to_string());
        }

        // Bare specifier - treat as relative to referrer
        let base = Url::parse(referrer).map_err(|e| e.to_string())?;
        let resolved = base.join(specifier).map_err(|e| e.to_string())?;
        Ok(resolved.to_string())
    }

    fn load_module_internal(&mut self, url: &str, _referrer: &str) -> Result<(), String> {
        if self.modules.contains_key(url) {
            return Ok(());
        }

        // Check for circular dependency
        if self.evaluating.contains_key(url) {
            return Err(format!("circular dependency detected: {}", url));
        }

        // Load source
        let (source, resolved_url) = self.loader.load(url)?;
        if resolved_url != url {
            // Redirected - check if already loaded
            if self.modules.contains_key(&resolved_url) {
                return Ok(());
            }
        }

        // Create module record
        let mut record = ModuleRecord {
            url: resolved_url.clone(),
            source,
            dependencies: Vec::new(),
            status: ModuleStatus::Uninstantiated,
            namespace: None,
            error: None,
        };

        // Parse imports to find dependencies (simplified - real impl would use proper parser)
        record.dependencies = self.parse_imports(&record.source)?;

        // Mark as evaluating for cycle detection
        self.evaluating.insert(resolved_url.clone(), ());

        // Load dependencies first
        for dep in &record.dependencies.clone() {
            let dep_url = self.resolve_specifier(dep, &resolved_url)?;
            self.load_module_internal(&dep_url, &resolved_url)?;
        }

        // Remove from evaluating
        self.evaluating.remove(&resolved_url);

        // Store module
        self.modules.insert(resolved_url, record);
        Ok(())
    }

    /// Parse import statements from module source (simplified).
    fn parse_imports(&self, source: &str) -> Result<Vec<String>, String> {
        let mut imports = Vec::new();
        // Simple regex-like parsing for import statements
        // This is a simplified version; production would use a proper JS parser
        for line in source.lines() {
            let line = line.trim();
            if line.starts_with("import ") {
                // import ... from "specifier"
                if let Some(from_idx) = line.find(" from ") {
                    let after_from = &line[from_idx + 6..].trim();
                    if after_from.starts_with('"') && after_from.ends_with('"') {
                        let specifier = &after_from[1..after_from.len() - 1];
                        imports.push(specifier.to_string());
                    } else if after_from.starts_with('\'') && after_from.ends_with('\'') {
                        let specifier = &after_from[1..after_from.len() - 1];
                        imports.push(specifier.to_string());
                    }
                }
            } else if line.starts_with("export ") && line.contains(" from ") {
                // export ... from "specifier"
                if let Some(from_idx) = line.find(" from ") {
                    let after_from = &line[from_idx + 6..].trim();
                    if after_from.starts_with('"') && after_from.ends_with('"') {
                        let specifier = &after_from[1..after_from.len() - 1];
                        imports.push(specifier.to_string());
                    } else if after_from.starts_with('\'') && after_from.ends_with('\'') {
                        let specifier = &after_from[1..after_from.len() - 1];
                        imports.push(specifier.to_string());
                    }
                }
            }
            // Dynamic import() - not handled in static analysis
        }
        Ok(imports)
    }

    /// Get module record by URL.
    pub fn get_module(&self, url: &str) -> Option<&ModuleRecord> {
        self.modules.get(url)
    }

    /// Get mutable module record by URL.
    pub fn get_module_mut(&mut self, url: &str) -> Option<&mut ModuleRecord> {
        self.modules.get_mut(url)
    }

    /// Topologically sort modules for evaluation order.
    pub fn evaluation_order(&self) -> Result<Vec<String>, String> {
        let mut visited = HashMap::new();
        let mut order = Vec::new();

        fn visit(
            url: &str,
            modules: &HashMap<String, ModuleRecord>,
            visited: &mut HashMap<String, bool>,
            order: &mut Vec<String>,
        ) -> Result<(), String> {
            if visited.get(url) == Some(&true) {
                return Ok(());
            }
            if visited.get(url) == Some(&false) {
                return Err(format!("circular dependency: {}", url));
            }

            visited.insert(url.to_string(), false);

            if let Some(module) = modules.get(url) {
                for dep in &module.dependencies {
                    // Resolve dep relative to this module
                    let dep_url = if dep.starts_with("http://") || dep.starts_with("https://") || dep.starts_with("file://") || dep.starts_with("/") {
                        dep.clone()
                    } else {
                        let base = Url::parse(url).map_err(|e| e.to_string())?;
                        base.join(dep).map_err(|e| e.to_string())?.to_string()
                    };
                    visit(&dep_url, modules, visited, order)?;
                }
            }

            visited.insert(url.to_string(), true);
            order.push(url.to_string());
            Ok(())
        }

        for url in self.modules.keys() {
            visit(url, &self.modules, &mut visited, &mut order)?;
        }

        Ok(order)
    }
}

/// Evaluate a module using QuickJS-NG's native module support.
///
/// KYVELIX-W140A: enters the thread-affinity guard (module evaluation runs
/// arbitrary JS on the runtime); a violation rides the `String` channel.
pub fn eval_module(ctx: &mut Context, code: &str, filename: &str) -> Result<JsValue, String> {
    let _affinity = ctx
        .enter_affinity()
        .map_err(|v| v.to_string())?;
    let mut c_code = Vec::with_capacity(code.len() + 1);
    c_code.extend_from_slice(code.as_bytes());
    c_code.push(0);
    let c_file = CString::new(filename).map_err(|_| "invalid filename".to_string())?;

    let v = unsafe {
        ffi::JS_Eval(
            ctx.raw(),
            c_code.as_ptr().cast(),
            code.len(),
            c_file.as_ptr(),
            ffi::JS_EVAL_TYPE_MODULE,
        )
    };

    if ffi::js_value_get_tag(v) == ffi::JS_TAG_EXCEPTION as i32 {
        let exc = unsafe { ffi::JS_GetException(ctx.raw()) };
        let exc_val = JsValue::from_raw(NonNull::new(ctx.raw()).unwrap(), exc);
        Err(exc_val.to_display_string())
    } else {
        Ok(JsValue::from_raw(NonNull::new(ctx.raw()).unwrap(), v))
    }
}

/// Evaluate a module and return its namespace object.
pub fn eval_module_namespace(ctx: &mut Context, code: &str, filename: &str) -> Result<JsValue, String> {
    let module_val = eval_module(ctx, code, filename)?;
    // The module value is a module namespace object when evaluated
    Ok(module_val)
}

/// Compile a module without executing (returns module object).
///
/// KYVELIX-W140A: guarded like [`eval_module`] (the parser allocates on the
/// runtime).
pub fn compile_module(ctx: &mut Context, code: &str, filename: &str) -> Result<JsValue, String> {
    let _affinity = ctx
        .enter_affinity()
        .map_err(|v| v.to_string())?;
    let mut c_code = Vec::with_capacity(code.len() + 1);
    c_code.extend_from_slice(code.as_bytes());
    c_code.push(0);
    let c_file = CString::new(filename).map_err(|_| "invalid filename".to_string())?;

    let v = unsafe {
        ffi::JS_Eval(
            ctx.raw(),
            c_code.as_ptr().cast(),
            code.len(),
            c_file.as_ptr(),
            ffi::JS_EVAL_TYPE_MODULE | ffi::JS_EVAL_FLAG_COMPILE_ONLY,
        )
    };

    if ffi::js_value_get_tag(v) == ffi::JS_TAG_EXCEPTION as i32 {
        let exc = unsafe { ffi::JS_GetException(ctx.raw()) };
        let exc_val = JsValue::from_raw(NonNull::new(ctx.raw()).unwrap(), exc);
        Err(exc_val.to_display_string())
    } else {
        Ok(JsValue::from_raw(NonNull::new(ctx.raw()).unwrap(), v))
    }
}

/// Instantiate a compiled module (resolve dependencies).
///
/// KYVELIX-W140A: guarded like [`eval_module`] (resolution runs module
/// callbacks on the runtime).
pub fn instantiate_module(ctx: &mut Context, module: &JsValue) -> Result<(), String> {
    let _affinity = ctx
        .enter_affinity()
        .map_err(|v| v.to_string())?;
    let ret = unsafe { ffi::JS_ResolveModule(ctx.raw(), module.raw()) };
    if ret < 0 {
        let exc = unsafe { ffi::JS_GetException(ctx.raw()) };
        let exc_val = JsValue::from_raw(NonNull::new(ctx.raw()).unwrap(), exc);
        Err(exc_val.to_display_string())
    } else {
        Ok(())
    }
}

/// Evaluate an instantiated module.
///
/// KYVELIX-W140A: guarded like [`eval_module`].
pub fn evaluate_module(ctx: &mut Context, module: &JsValue) -> Result<JsValue, String> {
    let _affinity = ctx
        .enter_affinity()
        .map_err(|v| v.to_string())?;
    let v = unsafe { ffi::JS_EvalFunction(ctx.raw(), module.raw()) };
    if ffi::js_value_get_tag(v) == ffi::JS_TAG_EXCEPTION as i32 {
        let exc = unsafe { ffi::JS_GetException(ctx.raw()) };
        let exc_val = JsValue::from_raw(NonNull::new(ctx.raw()).unwrap(), exc);
        Err(exc_val.to_display_string())
    } else {
        Ok(JsValue::from_raw(NonNull::new(ctx.raw()).unwrap(), v))
    }
}

/// Module cache for compiled modules.
pub struct ModuleCache {
    cache: Mutex<HashMap<String, JsValue>>, // url -> compiled module
}

impl ModuleCache {
    pub fn new() -> Self {
        Self { cache: Mutex::new(HashMap::new()) }
    }

    pub fn get(&self, url: &str) -> Option<JsValue> {
        self.cache.lock().ok()?.get(url).cloned()
    }

    pub fn set(&self, url: String, module: JsValue) {
        if let Ok(mut cache) = self.cache.lock() {
            cache.insert(url, module);
        }
    }

    pub fn clear(&self) {
        if let Ok(mut cache) = self.cache.lock() {
            cache.clear();
        }
    }
}

impl Default for ModuleCache {
    fn default() -> Self {
        Self::new()
    }
}

/// Host function for dynamic import().
pub fn register_dynamic_import(ctx: &mut Context, loader: Arc<dyn ModuleLoader>) -> Result<(), String> {
    let loader_clone = loader.clone();
    ctx.register_fn("__kyvelix_dynamic_import", 1, move |ctx, args| {
        if args.is_empty() {
            return Err("import() requires a specifier".into());
        }
        let specifier = args[0].to_display_string();

        // For now, we'll use a simple file loader
        // In production, this would use the module graph
        let referrer = "file:///"; // Would get from import.meta.url
        let resolved = if specifier.starts_with("./") || specifier.starts_with("../") {
            format!("{}{}", referrer.trim_end_matches('/'), &specifier[1..])
        } else {
            specifier
        };

        let (source, _) = loader_clone.load(&resolved).map_err(|e| e.to_string())?;
        let module_val = eval_module(ctx, &source, &resolved).map_err(|e| e.to_string())?;

        // Return a promise that resolves to the module namespace
        // This is simplified - real implementation would use proper promise APIs
        Ok(serde_json::json!({
            "type": "module",
            "namespace": module_val.to_json()
        }))
    })?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn import_map_parse() {
        let json = r#"{
            "imports": {
                "lodash": "/node_modules/lodash.js",
                "react/": "/node_modules/react/"
            },
            "scopes": {
                "/app/": {
                    "utils": "/app/utils.js"
                }
            },
            "integrity": {
                "lodash": "sha256-abc123"
            }
        }"#;
        let map = ImportMap::parse(json).unwrap();
        assert_eq!(map.imports.get("lodash"), Some(&"/node_modules/lodash.js".to_string()));
        assert_eq!(map.imports.get("react/"), Some(&"/node_modules/react/".to_string()));
        assert_eq!(map.scopes.get("/app/").unwrap().get("utils"), Some(&"/app/utils.js".to_string()));
        assert_eq!(map.integrity.get("lodash"), Some(&"sha256-abc123".to_string()));
    }

    #[test]
    fn import_map_resolve() {
        let json = r#"{
            "imports": {
                "lodash": "/node_modules/lodash.js",
                "react/": "/node_modules/react/"
            }
        }"#;
        let map = ImportMap::parse(json).unwrap();
        assert_eq!(map.resolve("lodash", "/app/main.js"), Some("/node_modules/lodash.js".to_string()));
        assert_eq!(map.resolve("react/hooks", "/app/main.js"), Some("/node_modules/react/hooks".to_string()));
        assert_eq!(map.resolve("unknown", "/app/main.js"), None);
    }

    #[test]
    fn module_graph_simple() {
        let loader = Arc::new(FileModuleLoader::new("/tmp"));
        let graph = ModuleGraph::new(loader);

        // This would need actual files to test
        // Just test the structure
        assert!(graph.modules.is_empty());
    }
}