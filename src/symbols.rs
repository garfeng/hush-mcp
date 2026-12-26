use crate::error::ApiError;
use crate::types::home_dir;
use rquickjs::{Context, Ctx, Runtime, Value as JsValue};
use serde_json::{json, Value};
use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Instant, UNIX_EPOCH};

pub const DEFAULT_SYMBOL_TIMEOUT_MS: u64 = 100;

pub const EMBEDDED_SYMBOL_PLUGINS: &[(&str, &str)] = &[
    ("rs.js", include_str!("../symbols/rs.js")),
    ("cs.js", include_str!("../symbols/cs.js")),
    ("md.js", include_str!("../symbols/md.js")),
    ("py.js", include_str!("../symbols/py.js")),
    ("go.js", include_str!("../symbols/go.js")),
    ("ts.js", include_str!("../symbols/ts.js")),
    ("cpp.js", include_str!("../symbols/cpp.js")),
];

#[derive(Debug, Clone)]
pub struct SymbolInfo {
    pub kind: String,
    pub level: usize,
    pub line: usize,
    pub end_line: usize,
    pub signature: String,
}

#[derive(Debug, Clone, Copy)]
pub struct RefDefaults {
    pub before: usize,
    pub after: usize,
}

impl Default for RefDefaults {
    fn default() -> Self {
        Self { before: 2, after: 2 }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct DefDefaults {
    pub before: usize,
    pub max_lines: usize,
    pub fallback_after: usize,
}

impl Default for DefDefaults {
    fn default() -> Self {
        Self { before: 2, max_lines: 80, fallback_after: 35 }
    }
}

#[derive(Debug, Clone, Default)]
pub struct PluginDefaults {
    pub ref_ctx: RefDefaults,
    pub def_ctx: DefDefaults,
    pub by_kind: HashMap<String, DefDefaults>,
}

impl PluginDefaults {
    pub fn def_for_kind(&self, kind: &str) -> DefDefaults {
        self.by_kind.get(&kind.to_ascii_lowercase()).copied().unwrap_or(self.def_ctx)
    }
}

#[derive(Debug, Clone, Default)]
pub struct SymbolExtraction {
    pub has_plugin: bool,
    pub symbols: Vec<SymbolInfo>,
    pub aliases: HashMap<String, Vec<String>>,
    pub defaults: PluginDefaults,
    pub available_kinds: Vec<String>,
}

impl SymbolExtraction {
    pub fn resolve_kind_targets(&self, kind: &str) -> Vec<String> {
        let k = kind.trim().to_ascii_lowercase();
        if let Some(targets) = self.aliases.get(&k) {
            if !targets.is_empty() {
                return targets.clone();
            }
        }
        vec![k]
    }
}

struct CachedPlugin {
    mtime_nanos: u128,
    extensions: Vec<String>,
    aliases: HashMap<String, Vec<String>>,
    defaults: PluginDefaults,
}

struct PersistentJsEngine {
    _rt: Runtime,
    ctx: Context,
    deadline_ms: Arc<AtomicU64>,
    builtins_loaded: bool,
    plugin_cache: HashMap<String, CachedPlugin>,
}

struct DeadlineGuard(Arc<AtomicU64>);
impl Drop for DeadlineGuard {
    fn drop(&mut self) {
        self.0.store(0, Ordering::Relaxed);
    }
}

static JS_INIT_COUNT: AtomicUsize = AtomicUsize::new(0);

pub fn persistent_js_init_count() -> usize {
    JS_INIT_COUNT.load(Ordering::Relaxed)
}

fn monotonic_ms() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_millis().max(1) as u64
}

thread_local! {
    static JS_ENGINE: RefCell<Option<PersistentJsEngine>> = const { RefCell::new(None) };
}

impl PersistentJsEngine {
    fn new() -> Result<Self, ApiError> {
        let rt = Runtime::new().map_err(|e| ApiError::internal(format!("quickjs init: {}", e)))?;
        rt.set_memory_limit(32 * 1024 * 1024);
        rt.set_max_stack_size(512 * 1024);
        let deadline_ms = Arc::new(AtomicU64::new(0));
        let dl_clone = Arc::clone(&deadline_ms);
        rt.set_interrupt_handler(Some(Box::new(move || {
            let d = dl_clone.load(Ordering::Relaxed);
            d != 0 && monotonic_ms() >= d
        })));
        let ctx = Context::full(&rt).map_err(|e| ApiError::internal(format!("quickjs ctx: {}", e)))?;
        ctx.with(|js| -> Result<(), String> {
            let _: JsValue = js
                .eval(b"globalThis.__lsh_sym_plugins = Object.create(null);")
                .map_err(|e| e.to_string())?;
            Ok(())
        })
        .map_err(ApiError::internal)?;
        JS_INIT_COUNT.fetch_add(1, Ordering::Relaxed);
        Ok(Self {
            _rt: rt,
            ctx,
            deadline_ms,
            builtins_loaded: false,
            plugin_cache: HashMap::new(),
        })
    }

    fn arm_deadline(&self, timeout_ms: u64) -> DeadlineGuard {
        let dl = monotonic_ms().saturating_add(timeout_ms.max(1));
        self.deadline_ms.store(dl, Ordering::Relaxed);
        DeadlineGuard(Arc::clone(&self.deadline_ms))
    }

    fn is_timed_out(&self) -> bool {
        let d = self.deadline_ms.load(Ordering::Relaxed);
        d != 0 && monotonic_ms() >= d
    }

    fn compile_and_cache_plugin(&mut self, key: &str, mtime_nanos: u128, source: &str) -> Result<(), ApiError> {
        let _guard = self.arm_deadline(DEFAULT_SYMBOL_TIMEOUT_MS);
        let key_json = serde_json::to_string(key).unwrap_or_else(|_| "\"\"".into());
        let wrapper = format!(
            "(function(){{\n{source}\nconst __p={{\n  extensions:typeof extensions!=='undefined'&&Array.isArray(extensions)?extensions:[],\n  aliases:typeof aliases!=='undefined'&&aliases&&typeof aliases==='object'?aliases:{{}},\n  defaults:typeof defaults!=='undefined'&&defaults&&typeof defaults==='object'?defaults:{{}},\n  extract:typeof extract==='function'?extract:null\n}};\nglobalThis.__lsh_sym_plugins[{key_json}]=__p;\nreturn JSON.stringify({{extensions:__p.extensions,aliases:__p.aliases,defaults:__p.defaults}});\n}})();"
        );

        let meta_json = self
            .ctx
            .with(|js| -> Result<String, String> {
                let val: JsValue = js.eval(wrapper.as_bytes()).map_err(|e| e.to_string())?;
                Ok(val.as_string().and_then(|s| s.to_string().ok()).unwrap_or_default())
            })
            .map_err(|e| {
                if self.is_timed_out() {
                    ApiError::internal(format!("symbol plugin '{}' load timed out", key))
                } else {
                    ApiError::internal(format!("symbol plugin '{}' load error: {}", key, e))
                }
            })?;

        let v: Value = serde_json::from_str(&meta_json).unwrap_or(Value::Null);
        let extensions: Vec<String> = v
            .get("extensions")
            .and_then(|x| x.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|e| e.as_str())
                    .map(|s| s.trim().trim_start_matches('.').to_ascii_lowercase())
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default();

        let mut aliases: HashMap<String, Vec<String>> = HashMap::new();
        if let Some(obj) = v.get("aliases").and_then(|x| x.as_object()) {
            for (k, val) in obj {
                let key_l = k.trim().to_ascii_lowercase();
                if key_l.is_empty() {
                    continue;
                }
                let mut targets = Vec::new();
                if let Some(arr) = val.as_array() {
                    for item in arr {
                        if let Some(s) = item.as_str() {
                            let sl = s.trim().to_ascii_lowercase();
                            if !sl.is_empty() {
                                targets.push(sl);
                            }
                        }
                    }
                } else if let Some(s) = val.as_str() {
                    let sl = s.trim().to_ascii_lowercase();
                    if !sl.is_empty() {
                        targets.push(sl);
                    }
                }
                if !targets.is_empty() {
                    aliases.insert(key_l, targets);
                }
            }
        }

        let defaults = parse_plugin_defaults(v.get("defaults"));
        self.plugin_cache.insert(
            key.to_string(),
            CachedPlugin {
                mtime_nanos,
                extensions,
                aliases,
                defaults,
            },
        );
        Ok(())
    }

    fn ensure_builtins_loaded(&mut self) {
        if self.builtins_loaded {
            return;
        }
        self.builtins_loaded = true;
        for &(name, src) in EMBEDDED_SYMBOL_PLUGINS {
            let key = format!("builtin:{}", name);
            let _ = self.compile_and_cache_plugin(&key, 0, src);
        }
    }

    fn load_disk_dir_plugins(&mut self, dir: &Path) -> Vec<String> {
        let Ok(rd) = fs::read_dir(dir) else {
            return Vec::new();
        };
        let mut files: Vec<PathBuf> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("js")))
            .collect();
        files.sort();
        let mut keys = Vec::new();
        for f in files {
            let mtime_nanos = fs::metadata(&f)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let key = format!("disk:{}", f.display());
            let needs_load = match self.plugin_cache.get(&key) {
                Some(cached) => cached.mtime_nanos != mtime_nanos,
                None => true,
            };
            if needs_load {
                if let Ok(src) = fs::read_to_string(&f) {
                    if self.compile_and_cache_plugin(&key, mtime_nanos, &src).is_ok() {
                        keys.push(key);
                    }
                }
            } else {
                keys.push(key);
            }
        }
        keys
    }

    fn resolve_plugin_for_ext(&mut self, cwd: &Path, ext: &str) -> Option<String> {
        let ext_l = ext.trim().trim_start_matches('.').to_ascii_lowercase();
        if ext_l.is_empty() {
            return None;
        }
        // Tier 0: <cwd>/.lsh/symbols/*.js
        let local_dir = cwd.join(".lsh").join("symbols");
        if local_dir.is_dir() {
            let keys = self.load_disk_dir_plugins(&local_dir);
            for k in keys {
                if self.plugin_cache.get(&k).is_some_and(|p| p.extensions.iter().any(|e| e == &ext_l)) {
                    return Some(k);
                }
            }
        }
        // Tier 1: ~/.lsh/symbols/*.js
        if let Some(home) = home_dir() {
            let user_dir = home.join(".lsh").join("symbols");
            if user_dir != local_dir && user_dir.is_dir() {
                let keys = self.load_disk_dir_plugins(&user_dir);
                for k in keys {
                    if self.plugin_cache.get(&k).is_some_and(|p| p.extensions.iter().any(|e| e == &ext_l)) {
                        return Some(k);
                    }
                }
            }
        }
        // Tier 2: Built-in symbols/*.js
        self.ensure_builtins_loaded();
        for &(name, _) in EMBEDDED_SYMBOL_PLUGINS {
            let key = format!("builtin:{}", name);
            if self.plugin_cache.get(&key).is_some_and(|p| p.extensions.iter().any(|e| e == &ext_l)) {
                return Some(key);
            }
        }
        None
    }
}

pub fn with_persistent_quickjs<T, F>(timeout_ms: u64, f: F) -> Result<T, ApiError>
where
    F: FnOnce(Ctx<'_>, &dyn Fn() -> bool) -> Result<T, String>,
{
    JS_ENGINE.with(|cell| {
        let mut slot = cell.borrow_mut();
        if slot.is_none() {
            *slot = Some(PersistentJsEngine::new()?);
        }
        let eng = slot.as_mut().unwrap();
        let _guard = eng.arm_deadline(timeout_ms);
        let dl = Arc::clone(&eng.deadline_ms);
        let timed_out = move || {
            let d = dl.load(Ordering::Relaxed);
            d != 0 && monotonic_ms() >= d
        };
        eng.ctx.with(|js| f(js, &timed_out)).map_err(ApiError::internal)
    })
}

fn parse_def_defaults(val: Option<&Value>, base: DefDefaults) -> DefDefaults {
    let Some(obj) = val.and_then(|v| v.as_object()) else {
        return base;
    };
    DefDefaults {
        before: obj.get("before").and_then(|x| x.as_u64()).map(|n| n as usize).unwrap_or(base.before),
        max_lines: obj
            .get("maxLines")
            .or_else(|| obj.get("max_lines"))
            .and_then(|x| x.as_u64())
            .map(|n| (n as usize).max(1))
            .unwrap_or(base.max_lines),
        fallback_after: obj
            .get("fallbackAfter")
            .or_else(|| obj.get("fallback_after"))
            .and_then(|x| x.as_u64())
            .map(|n| n as usize)
            .unwrap_or(base.fallback_after),
    }
}

fn parse_plugin_defaults(val: Option<&Value>) -> PluginDefaults {
    let mut out = PluginDefaults::default();
    let Some(obj) = val.and_then(|v| v.as_object()) else {
        return out;
    };
    if let Some(ref_obj) = obj.get("ref").and_then(|v| v.as_object()) {
        out.ref_ctx = RefDefaults {
            before: ref_obj.get("before").and_then(|x| x.as_u64()).map(|n| n as usize).unwrap_or(2),
            after: ref_obj.get("after").and_then(|x| x.as_u64()).map(|n| n as usize).unwrap_or(2),
        };
    }
    out.def_ctx = parse_def_defaults(obj.get("def"), DefDefaults::default());
    for (k, v) in obj {
        let kl = k.trim().to_ascii_lowercase();
        if kl == "ref" || kl == "def" || kl.is_empty() {
            continue;
        }
        if v.is_object() {
            out.by_kind.insert(kl, parse_def_defaults(Some(v), out.def_ctx));
        }
    }
    out
}

struct RawSymbol {
    kind: String,
    level: usize,
    line: usize,
    end_line: Option<usize>,
    signature: String,
}

fn finalize_symbol_ranges(raw: Vec<RawSymbol>, lines: &[&str], defaults: &PluginDefaults) -> Vec<SymbolInfo> {
    let total = lines.len();
    let mut out = Vec::with_capacity(raw.len());
    for (i, s) in raw.iter().enumerate() {
        if s.line == 0 || s.line > total {
            continue;
        }
        let cfg = defaults.def_for_kind(&s.kind);
        let max_end = s.line.saturating_add(cfg.max_lines.saturating_sub(1)).min(total);
        let end_line = if let Some(el) = s.end_line.filter(|&e| e >= s.line) {
            el.min(max_end).min(total)
        } else {
            let mut cand = if let Some(next) = raw[i + 1..].iter().find(|n| n.level <= s.level && n.line > s.line) {
                let mut c = next.line.saturating_sub(1).min(total);
                while c > s.line && lines[c - 1].trim().is_empty() {
                    c -= 1;
                }
                c
            } else {
                s.line.saturating_add(cfg.fallback_after).min(total)
            };
            if cand > max_end {
                cand = max_end;
            }
            cand.max(s.line)
        };
        out.push(SymbolInfo {
            kind: s.kind.clone(),
            level: s.level,
            line: s.line,
            end_line,
            signature: s.signature.clone(),
        });
    }
    out
}

pub fn extract_symbols_for_lines(cwd: &Path, path_display: &str, ext: &str, lines: &[&str]) -> SymbolExtraction {
    let ext_l = ext.trim().trim_start_matches('.').to_ascii_lowercase();
    if ext_l.is_empty() || lines.is_empty() {
        return SymbolExtraction::default();
    }

    JS_ENGINE.with(|cell| {
        let mut slot = cell.borrow_mut();
        if slot.is_none() {
            match PersistentJsEngine::new() {
                Ok(e) => *slot = Some(e),
                Err(_) => return SymbolExtraction::default(),
            }
        }
        let eng = slot.as_mut().unwrap();
        let Some(plugin_key) = eng.resolve_plugin_for_ext(cwd, &ext_l) else {
            return SymbolExtraction::default();
        };

        let (aliases, defaults) = match eng.plugin_cache.get(&plugin_key) {
            Some(c) => (c.aliases.clone(), c.defaults.clone()),
            None => return SymbolExtraction::default(),
        };

        let _guard = eng.arm_deadline(DEFAULT_SYMBOL_TIMEOUT_MS);
        let ctx_json = json!({
            "path": path_display,
            "ext": ext_l,
            "lines": lines,
        })
        .to_string();
        let key_json = serde_json::to_string(&plugin_key).unwrap_or_else(|_| "\"\"".into());

        let raw_json = eng.ctx.with(|js| -> Result<String, String> {
            let g = js.globals();
            g.set("__lsh_sym_ctx_json", ctx_json).map_err(|e| e.to_string())?;
            let code = format!(
                "(function(){{const p=globalThis.__lsh_sym_plugins[{key_json}];if(!p||typeof p.extract!=='function')return '[]';const r=p.extract(JSON.parse(__lsh_sym_ctx_json));return JSON.stringify(Array.isArray(r)?r:[]);}})();"
            );
            let val: JsValue = js.eval(code.as_bytes()).map_err(|e| e.to_string())?;
            Ok(val.as_string().and_then(|s| s.to_string().ok()).unwrap_or_else(|| "[]".into()))
        });

        let parsed_arr: Vec<Value> = raw_json
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();

        let mut raw_syms = Vec::with_capacity(parsed_arr.len());
        for item in parsed_arr {
            let Some(obj) = item.as_object() else { continue };
            let kind = obj
                .get("kind")
                .and_then(|v| v.as_str())
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "def".into());
            let level = obj.get("level").and_then(|v| v.as_u64()).map(|n| (n as usize).max(1)).unwrap_or(1);
            let Some(line) = obj.get("line").and_then(|v| v.as_u64()).map(|n| n as usize).filter(|&n| n >= 1) else {
                continue;
            };
            let end_line = obj
                .get("endLine")
                .or_else(|| obj.get("end_line"))
                .and_then(|v| v.as_u64())
                .map(|n| n as usize)
                .filter(|&n| n >= line);
            let signature = obj
                .get("signature")
                .and_then(|v| v.as_str())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| lines.get(line - 1).map(|l| l.trim().to_string()).unwrap_or_default());
            raw_syms.push(RawSymbol { kind, level, line, end_line, signature });
        }

        let symbols = finalize_symbol_ranges(raw_syms, lines, &defaults);
        let mut avail = BTreeSet::new();
        for s in &symbols {
            avail.insert(s.kind.clone());
        }
        for targets in aliases.values() {
            for t in targets {
                avail.insert(t.clone());
            }
        }
        for k in defaults.by_kind.keys() {
            avail.insert(k.clone());
        }

        SymbolExtraction {
            has_plugin: true,
            symbols,
            aliases,
            defaults,
            available_kinds: avail.into_iter().collect(),
        }
    })
}
