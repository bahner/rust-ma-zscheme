//! YAML/file-backed [`DotRegistry`] for ma-zscheme.
//!
//! `SchemeConfig` stores dot-path key-value pairs in a YAML file under
//! `$XDG_CONFIG_HOME/ma/<slug>.my.yaml`. It is the default persistent backend
//! for the `zscheme` CLI's local `.my.*` profile data.
//!
//! The file mirrors the path tree as nested YAML mappings, so
//! `my/aliases/Fiona` is written as `my: { aliases: { Fiona: … } }` (block
//! style). Loading also accepts flat keys, in either the stored `my/aliases/Fiona`
//! form or the terminal's `.my.aliases.Fiona` form, so hand-written files may
//! use whichever shape reads best. Every leaf is a string; numbers, booleans,
//! and nulls are read as their scalar text. Hosts call [`DotRegistry::persist`]
//! after a set or delete, which writes the map back to the file it was loaded
//! from.
//!
//! # Example
//!
//! ```no_run
//! use ma_zscheme_yaml::SchemeConfig;
//! use ma_zscheme::DotRegistry;
//!
//! let path = SchemeConfig::default_path("zscheme").unwrap();
//! let mut cfg = SchemeConfig::load(&path);
//! cfg.set("my/aliases/sky", "did:ma:abc");
//! cfg.persist().unwrap();
//! ```

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use ma_zscheme::DotRegistry;
use yaml_serde::{Mapping, Value};

// ── SchemeConfig ───────────────────────────────────────────────────────────

/// Flat key-value configuration store backed by a YAML file.
///
/// Keys are stored in canonical slash form (e.g. `"my/aliases/sky"`); the
/// dot form is accepted wherever a path is supplied, including file keys.
#[derive(Clone, Default)]
pub struct SchemeConfig {
    data: HashMap<String, String>,
    /// File this config was loaded from; enables write-through persistence.
    /// `None` for purely in-memory stores created with [`SchemeConfig::new`].
    path: Option<PathBuf>,
}

impl SchemeConfig {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Load from a YAML file. Returns an empty config if the file is absent.
    ///
    /// Nested mappings, flat slash keys, and dot paths are all flattened to
    /// the canonical `my/aliases/sky` form. A missing file is still
    /// remembered, so the first [`persist`][SchemeConfig::persist] creates it.
    #[must_use]
    pub fn load(path: &Path) -> Self {
        let value: Value = std::fs::read_to_string(path)
            .ok()
            .and_then(|text| yaml_serde::from_str(&text).ok())
            .unwrap_or(Value::Null);
        let mut data = HashMap::new();
        if matches!(value, Value::Mapping(_)) {
            flatten_into("", &value, &mut data);
        }
        Self {
            data,
            path: Some(path.to_path_buf()),
        }
    }

    /// Write the config back to the file it was loaded from.
    ///
    /// Purely in-memory configs (created with [`SchemeConfig::new`]) have no
    /// file and persist as a successful no-op.
    ///
    /// # Errors
    ///
    /// Returns `Err` if the file cannot be written.
    pub fn persist(&self) -> anyhow::Result<()> {
        match &self.path {
            Some(path) => self.save(path),
            None => Ok(()),
        }
    }

    /// Persist to a YAML file, creating parent directories as needed.
    ///
    /// The file is replaced atomically (write to a sibling temp file, then
    /// rename) and is readable only by the owner on Unix.
    ///
    /// # Errors
    ///
    /// Returns `Err` if the directory cannot be created or the file cannot be written.
    pub fn save(&self, path: &Path) -> anyhow::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let text = yaml_serde::to_string(&self.to_yaml()?)?;
        let temp = path.with_extension("tmp");
        std::fs::write(&temp, text)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&temp, std::fs::Permissions::from_mode(0o600))?;
        }
        if let Err(error) = std::fs::rename(&temp, path) {
            let _ = std::fs::remove_file(&temp);
            return Err(error.into());
        }
        Ok(())
    }

    /// Build the nested YAML tree for the current flat key set.
    ///
    /// A key that is both a leaf and the parent of another key cannot be
    /// represented as nested mappings; that is reported instead of silently
    /// dropping one of the values.
    fn to_yaml(&self) -> anyhow::Result<Value> {
        let mut pairs: Vec<(&str, &str)> = self
            .data
            .iter()
            .map(|(key, value)| (key.as_str(), value.as_str()))
            .collect();
        pairs.sort_unstable_by_key(|(key, _)| *key);

        let mut root = Mapping::new();
        for (key, value) in pairs {
            let segments: Vec<&str> = key.split('/').collect();
            insert_into(&mut root, &segments, value, key)?;
        }
        Ok(Value::Mapping(root))
    }

    /// Return the default data file path for `slug`:
    /// `$XDG_CONFIG_HOME/ma/<slug>.my.yaml`.
    ///
    /// # Errors
    ///
    /// Returns `Err` if the home/config directory cannot be determined.
    pub fn default_path(slug: &str) -> anyhow::Result<PathBuf> {
        let base = directories::BaseDirs::new()
            .ok_or_else(|| anyhow::anyhow!("cannot determine home directory"))?;
        Ok(base.config_dir().join("ma").join(format!("{slug}.my.yaml")))
    }

    /// Get a value at `path` (leading `.` or `/` optional).
    #[must_use]
    pub fn get_str(&self, path: &str) -> Option<String> {
        self.data.get(&normalize_key(path)).cloned()
    }

    /// Set a value at `path`.
    pub fn set(&mut self, path: &str, value: &str) {
        self.data.insert(normalize_key(path), value.to_string());
    }

    /// Delete the subtree rooted at `path`.
    pub fn delete_subtree(&mut self, path: &str) {
        let key = normalize_key(path);
        let prefix = format!("{key}/");
        self.data
            .retain(|k, _| k != &key && !k.starts_with(&prefix));
    }

    /// List all `(key, value)` pairs that are direct or indirect children of `path`.
    #[must_use]
    pub fn list(&self, path: &str) -> Vec<(String, String)> {
        let key = normalize_key(path);
        let prefix = format!("{key}/");
        let mut pairs: Vec<(String, String)> = self
            .data
            .iter()
            .filter(|(k, _)| k.starts_with(&prefix) || *k == &key)
            .map(|(k, v)| (format!(".{}", k.replace('/', ".")), v.clone()))
            .collect();
        pairs.sort_by(|(a, _), (b, _)| a.cmp(b));
        pairs
    }

    /// Resolve an alias name to its stored DID.
    #[must_use]
    pub fn resolve_alias(&self, name: &str) -> Option<String> {
        let bare = name.trim_start_matches('@');
        let key = format!("my/aliases/{bare}");
        self.data.get(&key).cloned()
    }
}

// ── DotRegistry impl ───────────────────────────────────────────────────────

impl DotRegistry for SchemeConfig {
    fn get(&self, path: &str) -> Option<String> {
        self.get_str(path)
    }

    fn set(&mut self, path: &str, value: &str) {
        SchemeConfig::set(self, path, value);
    }

    fn delete_subtree(&mut self, path: &str) {
        SchemeConfig::delete_subtree(self, path);
    }

    fn list(&self, prefix: &str) -> Vec<(String, String)> {
        SchemeConfig::list(self, prefix)
    }

    fn resolve_alias(&self, name: &str) -> Option<String> {
        SchemeConfig::resolve_alias(self, name)
    }

    fn persist(&self) -> Result<(), String> {
        SchemeConfig::persist(self).map_err(|error| error.to_string())
    }
}

// ── Helpers ────────────────────────────────────────────────────────────────

/// Flatten a parsed YAML tree into canonical slash keys with string leaves.
///
/// Mappings become path segments and sequences become numeric segments, so
/// nested files, flat slash keys, and dot keys all converge on the same map.
fn flatten_into(prefix: &str, value: &Value, out: &mut HashMap<String, String>) {
    match value {
        Value::Mapping(map) => {
            for (key, child) in map {
                let Some(segment) = scalar_key(key) else {
                    continue;
                };
                flatten_into(&join_segment(prefix, &segment), child, out);
            }
        }
        Value::Sequence(items) => {
            for (index, child) in items.iter().enumerate() {
                flatten_into(&join_segment(prefix, &index.to_string()), child, out);
            }
        }
        Value::Tagged(tagged) => flatten_into(prefix, &tagged.value, out),
        Value::String(text) => insert_leaf(prefix, text.clone(), out),
        Value::Bool(flag) => insert_leaf(prefix, flag.to_string(), out),
        Value::Number(number) => insert_leaf(prefix, number.to_string(), out),
        Value::Null => insert_leaf(prefix, String::new(), out),
    }
}

fn join_segment(prefix: &str, segment: &str) -> String {
    if prefix.is_empty() {
        segment.to_string()
    } else {
        format!("{prefix}/{segment}")
    }
}

fn insert_leaf(prefix: &str, value: String, out: &mut HashMap<String, String>) {
    if !prefix.is_empty() {
        out.insert(normalize_key(prefix), value);
    }
}

/// Render a scalar mapping key as a path segment. Non-scalar keys cannot be
/// addressed by the dot grammar and are ignored.
fn scalar_key(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Bool(flag) => Some(flag.to_string()),
        Value::Number(number) => Some(number.to_string()),
        Value::Null => Some(String::new()),
        Value::Mapping(_) | Value::Sequence(_) | Value::Tagged(_) => None,
    }
}

/// Insert one flat key into the nested tree, creating intermediate maps.
fn insert_into(
    map: &mut Mapping,
    segments: &[&str],
    value: &str,
    full_key: &str,
) -> anyhow::Result<()> {
    let Some((head, rest)) = segments.split_first() else {
        return Ok(());
    };
    let key = Value::String((*head).to_string());

    if rest.is_empty() {
        if map.contains_key(&key) {
            anyhow::bail!("{full_key} is both a leaf and a parent");
        }
        map.insert(key, Value::String(value.to_string()));
        return Ok(());
    }

    if !map.contains_key(&key) {
        map.insert(key.clone(), Value::Mapping(Mapping::new()));
    }
    let Some(Value::Mapping(child)) = map.get_mut(&key) else {
        anyhow::bail!("{full_key} is both a leaf and a parent");
    };
    insert_into(child, rest, value, full_key)
}

/// Convert a user-facing dot path or slash path to internal slash storage.
fn normalize_key(path: &str) -> String {
    path.trim_start_matches(['/', '.']).replace('.', "/")
}

// ── Tests ──────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use ma_zscheme::DotRegistry;

    // ── get_str / set ─────────────────────────────────────────────────────

    #[test]
    fn get_str_missing_returns_none() {
        assert!(SchemeConfig::new().get_str("my/nonexistent").is_none());
    }

    #[test]
    fn set_and_get_str() {
        let mut cfg = SchemeConfig::new();
        cfg.set("my/i18n", "nb");
        assert_eq!(cfg.get_str("my/i18n"), Some("nb".into()));
    }

    #[test]
    fn get_str_leading_prefix_stripped() {
        let mut cfg = SchemeConfig::new();
        cfg.set("my/i18n", "nb");
        assert_eq!(cfg.get_str("/my/i18n"), Some("nb".into()));
        assert_eq!(cfg.get_str(".my.i18n"), Some("nb".into()));
    }

    #[test]
    fn set_with_leading_dot() {
        let mut cfg = SchemeConfig::new();
        cfg.set(".my.i18n", "nb");
        assert_eq!(cfg.get_str("my/i18n"), Some("nb".into()));
    }

    // ── DotRegistry::get / set ────────────────────────────────────────────

    #[test]
    fn trait_get_and_set() {
        let mut cfg = SchemeConfig::new();
        DotRegistry::set(&mut cfg, ".my.i18n", "sv");
        assert_eq!(DotRegistry::get(&cfg, "my/i18n"), Some("sv".into()));
        assert_eq!(DotRegistry::get(&cfg, "/my/i18n"), Some("sv".into()));
        assert_eq!(DotRegistry::get(&cfg, ".my.i18n"), Some("sv".into()));
    }

    // ── delete_subtree ────────────────────────────────────────────────────

    #[test]
    fn delete_subtree_removes_children() {
        let mut cfg = SchemeConfig::new();
        cfg.set("my/aliases/sky", "did:ma:abc");
        cfg.set("my/aliases/ms", "did:ma:def");
        cfg.set("my/i18n", "nb");
        DotRegistry::delete_subtree(&mut cfg, "my/aliases");
        assert!(cfg.get_str("my/aliases/sky").is_none());
        assert!(cfg.get_str("my/aliases/ms").is_none());
        assert_eq!(cfg.get_str("my/i18n"), Some("nb".into())); // untouched
    }

    #[test]
    fn delete_exact_leaf() {
        let mut cfg = SchemeConfig::new();
        cfg.set("my/i18n", "nb");
        DotRegistry::delete_subtree(&mut cfg, "/my/i18n");
        assert!(cfg.get_str("my/i18n").is_none());
    }

    #[test]
    fn delete_absent_is_noop() {
        let mut cfg = SchemeConfig::new();
        cfg.set("my/i18n", "nb");
        DotRegistry::delete_subtree(&mut cfg, "my/nonexistent");
        assert_eq!(cfg.get_str("my/i18n"), Some("nb".into()));
    }

    // ── list ──────────────────────────────────────────────────────────────

    #[test]
    fn list_sorted_with_leading_slash() {
        let mut cfg = SchemeConfig::new();
        cfg.set("my/aliases/z", "did:ma:z");
        cfg.set("my/aliases/a", "did:ma:a");
        let pairs = DotRegistry::list(&cfg, "my/aliases");
        assert_eq!(pairs.len(), 2);
        assert_eq!(pairs[0].0, ".my.aliases.a");
        assert_eq!(pairs[1].0, ".my.aliases.z");
    }

    #[test]
    fn list_empty_when_no_match() {
        assert_eq!(
            DotRegistry::list(&SchemeConfig::new(), "my/nonexistent"),
            Vec::<(String, String)>::new()
        );
    }

    // ── resolve_alias ─────────────────────────────────────────────────────

    #[test]
    fn resolve_alias_found() {
        let mut cfg = SchemeConfig::new();
        cfg.set("my/aliases/sky", "did:ma:abc");
        assert_eq!(
            DotRegistry::resolve_alias(&cfg, "sky"),
            Some("did:ma:abc".into())
        );
    }

    #[test]
    fn resolve_alias_at_prefix_stripped() {
        let mut cfg = SchemeConfig::new();
        cfg.set("my/aliases/sky", "did:ma:abc");
        assert_eq!(
            DotRegistry::resolve_alias(&cfg, "@sky"),
            Some("did:ma:abc".into())
        );
    }

    #[test]
    fn resolve_alias_missing_returns_none() {
        assert!(DotRegistry::resolve_alias(&SchemeConfig::new(), "nobody").is_none());
    }

    // ── resolve_target (provided) ─────────────────────────────────────────

    #[test]
    fn resolve_target_did_passthrough() {
        let cfg = SchemeConfig::new();
        assert_eq!(
            DotRegistry::resolve_target(&cfg, "did:ma:abc#room"),
            Ok("did:ma:abc#room".into())
        );
    }

    #[test]
    fn resolve_target_alias_fragment() {
        let mut cfg = SchemeConfig::new();
        cfg.set("my/aliases/sky", "did:ma:abc");
        assert_eq!(
            DotRegistry::resolve_target(&cfg, "@sky#room"),
            Ok("did:ma:abc#room".into())
        );
    }

    #[test]
    fn resolve_target_unknown_is_err() {
        assert!(DotRegistry::resolve_target(&SchemeConfig::new(), "@nobody").is_err());
    }

    // ── save / load roundtrip ─────────────────────────────────────────────

    #[test]
    fn save_load_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.yaml");

        let mut cfg = SchemeConfig::new();
        cfg.set("my/aliases/sky", "did:ma:abc");
        cfg.set("my/i18n", "nb");
        cfg.save(&path).unwrap();

        let loaded = SchemeConfig::load(&path);
        assert_eq!(loaded.get_str("my/aliases/sky"), Some("did:ma:abc".into()));
        assert_eq!(loaded.get_str("my/i18n"), Some("nb".into()));
    }

    #[test]
    fn load_accepts_dot_path_file_keys() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.yaml");
        std::fs::write(&path, ".my.aliases.Fiona: did:ma:abc\n").unwrap();

        let cfg = SchemeConfig::load(&path);
        assert_eq!(cfg.get_str(".my.aliases.Fiona"), Some("did:ma:abc".into()));
        assert_eq!(cfg.get_str("my/aliases/Fiona"), Some("did:ma:abc".into()));
    }

    #[test]
    fn load_reads_scalars_as_strings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.yaml");
        std::fs::write(
            &path,
            "my/config/poll_ms: 500\nmy/flag: true\nmy/name: plain\n",
        )
        .unwrap();

        let cfg = SchemeConfig::load(&path);
        assert_eq!(cfg.get_str("my/config/poll_ms"), Some("500".into()));
        assert_eq!(cfg.get_str("my/flag"), Some("true".into()));
        assert_eq!(cfg.get_str("my/name"), Some("plain".into()));
    }

    #[test]
    fn load_absent_file_returns_empty() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nonexistent.yaml");
        let cfg = SchemeConfig::load(&path);
        assert!(cfg.get_str("my/anything").is_none());
    }

    #[test]
    fn default_path_names_the_my_profile_file() {
        let path = SchemeConfig::default_path("zscheme").expect("default path");
        assert!(
            path.to_string_lossy().ends_with("zscheme.my.yaml"),
            "unexpected data path: {}",
            path.display()
        );
    }

    #[test]
    fn persist_creates_the_file_and_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("zscheme.my.yaml");

        let mut cfg = SchemeConfig::load(&path);
        assert!(!path.exists());
        cfg.set(".my.aliases.Fiona", "did:ma:abc");
        cfg.persist().unwrap();
        assert!(path.exists());

        let reloaded = SchemeConfig::load(&path);
        assert_eq!(
            reloaded.get_str("my/aliases/Fiona"),
            Some("did:ma:abc".into())
        );
    }

    #[test]
    fn persist_applies_deletes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("zscheme.my.yaml");
        std::fs::write(&path, "my/aliases/Fiona: did:ma:abc\nmy/i18n: nb\n").unwrap();

        let mut cfg = SchemeConfig::load(&path);
        cfg.delete_subtree(".my.aliases");
        cfg.persist().unwrap();

        let reloaded = SchemeConfig::load(&path);
        assert!(reloaded.get_str("my/aliases/Fiona").is_none());
        assert_eq!(reloaded.get_str("my/i18n"), Some("nb".into()));
    }

    #[test]
    fn persist_without_a_file_is_a_noop() {
        SchemeConfig::new().persist().unwrap();
    }

    #[test]
    fn load_accepts_a_nested_tree() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("zscheme.my.yaml");
        std::fs::write(
            &path,
            "my:\n  aliases:\n    Fiona: did:ma:fiona\n  inbox:\n    0:\n      content: heisan\n",
        )
        .unwrap();

        let cfg = SchemeConfig::load(&path);
        assert_eq!(
            cfg.get_str(".my.aliases.Fiona"),
            Some("did:ma:fiona".into())
        );
        assert_eq!(cfg.get_str(".my.inbox.0.content"), Some("heisan".into()));
    }

    #[test]
    fn save_writes_a_nested_tree() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("zscheme.my.yaml");

        let mut cfg = SchemeConfig::new();
        cfg.set(".my.aliases.Fiona", "did:ma:fiona");
        cfg.set(".my.inbox.0.content", "heisan");
        cfg.save(&path).unwrap();

        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("aliases:\n    Fiona: did:ma:fiona"), "{text}");
        assert!(
            text.contains("inbox:\n    '0':\n      content: heisan"),
            "{text}"
        );

        let reloaded = SchemeConfig::load(&path);
        assert_eq!(
            reloaded.get_str(".my.aliases.Fiona"),
            Some("did:ma:fiona".into())
        );
        assert_eq!(
            reloaded.get_str(".my.inbox.0.content"),
            Some("heisan".into())
        );
    }

    #[test]
    fn save_reports_leaf_parent_conflicts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("zscheme.my.yaml");

        let mut cfg = SchemeConfig::new();
        cfg.set(".my.config", "leaf");
        cfg.set(".my.config.key", "child");
        let error = cfg.save(&path).unwrap_err().to_string();
        assert!(error.contains("both a leaf and a parent"), "{error}");
    }

    #[test]
    fn multiline_values_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("zscheme.my.yaml");

        let mut cfg = SchemeConfig::new();
        cfg.set(
            ".my.doc.boot.ma",
            "(display \"hei\")\n(display \"verden\")\n",
        );
        cfg.save(&path).unwrap();

        let reloaded = SchemeConfig::load(&path);
        assert_eq!(
            reloaded.get_str(".my.doc.boot.ma"),
            Some("(display \"hei\")\n(display \"verden\")\n".into())
        );
    }
}
