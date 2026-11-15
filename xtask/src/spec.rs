//! Чтение спеки устройства с наследованием от родителя и подстановкой переменных в значения.

use std::{collections::BTreeMap, fs, path::Path};

use anyhow::{Context, Result, bail, ensure};
use serde_yaml::{Mapping, Value};

use crate::context::{DeviceSpec, storage_image};

const PARENT_KEY: &str = "parent";
const VARS_KEY: &str = "vars";
const STORAGE_KEY: &str = "storage";
const STORAGE_PREFIX: &str = "storage.";
const PARENT_DEPTH_MAX: usize = 8;

pub(crate) fn load_spec(
    project_root: &Path,
    path: &Path,
    overrides: &[(&str, String)],
) -> Result<(DeviceSpec, String)> {
    let mut merged = merged(project_root, path, 0)?;
    let mut vars = take_vars(&mut merged)?;
    for (name, value) in overrides {
        let slot = vars
            .get_mut(*name)
            .with_context(|| format!("spec {} has no var '{name}' to override", path.display()))?;
        *slot = scalar(name, serde_yaml::from_str(value)?)?;
    }

    let storage = storage_names(&merged);
    let lookup = |key: &str| match key.strip_prefix(STORAGE_PREFIX) {
        Some(name) => storage
            .iter()
            .any(|known| known == name)
            .then(|| Value::String(storage_image(name).display().to_string())),
        None => vars.get(key).cloned(),
    };
    let mut merged = Value::Mapping(merged);
    expand_values(&mut merged, &lookup)?;

    let resolved = serde_yaml::to_string(&merged)
        .with_context(|| format!("Failed to write resolved spec {}", path.display()))?;
    let spec: DeviceSpec = serde_yaml::from_value(merged)
        .with_context(|| format!("Failed to parse spec {}", path.display()))?;

    for name in spec.storage.keys() {
        ensure!(
            !name.is_empty()
                && name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-'),
            "storage name '{name}' must consist of ASCII letters, digits and '-'"
        );
    }

    Ok((spec, resolved))
}

fn merged(project_root: &Path, path: &Path, depth: usize) -> Result<Mapping> {
    let text = fs::read_to_string(path)
        .with_context(|| format!("Failed to read spec {}", path.display()))?;
    let Value::Mapping(mut spec) = serde_yaml::from_str(&text)
        .with_context(|| format!("Failed to parse YAML of {}", path.display()))?
    else {
        bail!("spec {} is not a mapping", path.display());
    };

    let Some(parent) = spec.remove(PARENT_KEY) else {
        return Ok(spec);
    };
    let Value::String(parent) = parent else {
        bail!("'{PARENT_KEY}' of {} is not a path", path.display());
    };
    ensure!(
        depth < PARENT_DEPTH_MAX,
        "spec {} is deeper than {PARENT_DEPTH_MAX} parents",
        path.display()
    );

    let base = merged(project_root, &project_root.join(parent), depth + 1)?;
    Ok(overlay(base, spec))
}

fn overlay(mut base: Mapping, child: Mapping) -> Mapping {
    for (key, value) in child {
        match (base.remove(&key), value) {
            (_, Value::Null) => {}
            (Some(Value::Mapping(old)), Value::Mapping(new)) => {
                base.insert(key, Value::Mapping(overlay(old, new)));
            }
            (_, value) => {
                base.insert(key, value);
            }
        }
    }

    base
}

fn take_vars(spec: &mut Mapping) -> Result<BTreeMap<String, Value>> {
    let Some(vars) = spec.remove(VARS_KEY) else {
        return Ok(BTreeMap::new());
    };
    let Value::Mapping(vars) = vars else {
        bail!("'{VARS_KEY}' is not a mapping");
    };

    vars.into_iter()
        .map(|(key, value)| {
            let Value::String(key) = key else {
                bail!("a key of '{VARS_KEY}' is not a string");
            };
            let value = scalar(&key, value)?;

            Ok((key, value))
        })
        .collect()
}

fn scalar(name: &str, value: Value) -> Result<Value> {
    match value {
        Value::String(_) | Value::Number(_) | Value::Bool(_) => Ok(value),
        _ => bail!("var '{name}' is not a scalar"),
    }
}

fn storage_names(spec: &Mapping) -> Vec<String> {
    let Some(Value::Mapping(storage)) = spec.get(STORAGE_KEY) else {
        return Vec::new();
    };

    storage
        .keys()
        .filter_map(Value::as_str)
        .map(String::from)
        .collect()
}

fn expand_values(value: &mut Value, lookup: &impl Fn(&str) -> Option<Value>) -> Result<()> {
    match value {
        Value::String(text) => *value = expand(text, lookup)?,
        Value::Sequence(items) => {
            for item in items {
                expand_values(item, lookup)?;
            }
        }
        Value::Mapping(entries) => {
            for (_, item) in entries.iter_mut() {
                expand_values(item, lookup)?;
            }
        }
        _ => {}
    }

    Ok(())
}

fn expand(text: &str, lookup: &impl Fn(&str) -> Option<Value>) -> Result<Value> {
    let lookup =
        |key: &str| lookup(key).with_context(|| format!("unknown '${{{key}}}' in '{text}'"));
    // Строка из одной подстановки сохраняет тип значения переменной.
    if let Some(key) = text
        .strip_prefix("${")
        .and_then(|rest| rest.strip_suffix('}'))
        .filter(|key| !key.contains(['$', '{', '}']))
    {
        return lookup(key);
    }

    let mut expanded = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("${") {
        let (head, tail) = rest.split_at(start);
        let tail = &tail[2..];
        let end = tail
            .find('}')
            .with_context(|| format!("unclosed '${{' in '{text}'"))?;

        expanded.push_str(head);
        match lookup(&tail[..end])? {
            Value::String(value) => expanded.push_str(&value),
            value => expanded.push_str(serde_yaml::to_string(&value)?.trim_end()),
        }
        rest = &tail[end + 1..];
    }
    expanded.push_str(rest);

    Ok(Value::String(expanded))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::context::VolumeFormat;

    const BASE: &str = "\
device:
  name: Base
  arch: aarch64
boot:
  format: linux_arm64
  offset: 0x40200000
features: [power-semihosting]
vars:
  gic: 3
  cpus: 4
storage:
  data:
    format: ext4
    source: assets/ext4
run:
  - \"qemu -machine virt,gic-version=${gic} -smp ${cpus} -drive file=${storage.data}\"
";

    struct Specs(PathBuf);

    impl Specs {
        fn new(name: &str) -> Self {
            let root =
                std::env::temp_dir().join(format!("xtask-spec-{name}-{}", std::process::id()));
            fs::create_dir_all(&root).unwrap();
            fs::write(root.join("base.yaml"), BASE).unwrap();
            Self(root)
        }

        fn load(&self, name: &str, text: &str) -> Result<DeviceSpec> {
            fs::write(self.0.join(name), text)?;
            load_spec(&self.0, &self.0.join(name), &[]).map(|(spec, _)| spec)
        }
    }

    impl Drop for Specs {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_child_replaces_a_var_of_its_parent_and_keeps_the_rest() {
        let specs = Specs::new("child");
        let spec = specs
            .load("child.yaml", "parent: base.yaml\nvars:\n  gic: 2\n")
            .unwrap();

        assert_eq!(
            spec.run,
            ["qemu -machine virt,gic-version=2 -smp 4 -drive file=target/build/storage-data.img"]
        );
        assert_eq!(spec.features, ["power-semihosting"]);
        assert_eq!(spec.storage["data"].format, VolumeFormat::Ext4);
    }

    #[test]
    fn an_override_replaces_a_var_and_an_unknown_one_is_refused() {
        let specs = Specs::new("override");
        fs::write(specs.0.join("child.yaml"), "parent: base.yaml\n").unwrap();
        let path = specs.0.join("child.yaml");

        let (spec, _) = load_spec(&specs.0, &path, &[("cpus", String::from("8"))]).unwrap();
        let error = load_spec(&specs.0, &path, &[("memory", String::from("4096M"))]).unwrap_err();

        assert!(spec.run[0].contains("-smp 8 "), "{}", spec.run[0]);
        assert!(error.to_string().contains("'memory'"), "{error}");
    }

    #[test]
    fn the_resolved_spec_carries_the_parent_sections_without_the_parent_key() {
        let specs = Specs::new("resolved");
        fs::write(specs.0.join("child.yaml"), "parent: base.yaml\n").unwrap();
        let (_, resolved) = load_spec(&specs.0, &specs.0.join("child.yaml"), &[]).unwrap();
        let resolved: Mapping = serde_yaml::from_str(&resolved).unwrap();

        assert!(resolved.contains_key("device") && resolved.contains_key("boot"));
        assert!(!resolved.contains_key(PARENT_KEY));
    }

    #[test]
    fn a_var_expands_in_any_value_and_a_whole_placeholder_keeps_its_type() {
        let specs = Specs::new("values");
        let child = "parent: base.yaml\nvars:\n  offset: 4096\ndevice:\n  name: Base ${gic}\nboot:\n  offset: ${offset}\n";
        fs::write(specs.0.join("child.yaml"), child).unwrap();
        let (_, resolved) = load_spec(&specs.0, &specs.0.join("child.yaml"), &[]).unwrap();
        let resolved: Value = serde_yaml::from_str(&resolved).unwrap();

        assert_eq!(resolved["device"]["name"], "Base 3");
        assert_eq!(resolved["boot"]["offset"], 4096);
        assert!(resolved.get(VARS_KEY).is_none());
    }

    #[test]
    fn a_null_removes_the_key_of_the_parent() {
        let specs = Specs::new("null");
        let spec = specs
            .load("child.yaml", "parent: base.yaml\nfeatures: null\n")
            .unwrap();

        assert!(spec.features.is_empty());
    }

    #[test]
    fn an_unknown_name_in_a_value_is_refused() {
        let specs = Specs::new("unknown");
        let error = specs
            .load(
                "child.yaml",
                "parent: base.yaml\nstorage: null\nrun: [\"qemu ${storage.data}\"]\n",
            )
            .unwrap_err();

        assert!(error.to_string().contains("${storage.data}"), "{error}");
    }

    #[test]
    fn a_parent_cycle_is_refused() {
        let specs = Specs::new("cycle");
        fs::write(specs.0.join("loop.yaml"), "parent: loop.yaml\n").unwrap();
        let error = load_spec(&specs.0, &specs.0.join("loop.yaml"), &[]).unwrap_err();

        assert!(error.to_string().contains("parents"), "{error}");
    }

    #[test]
    fn a_storage_name_outside_the_file_name_alphabet_is_refused() {
        let specs = Specs::new("name");
        let error = specs
            .load(
                "child.yaml",
                "parent: base.yaml\nstorage:\n  ../data:\n    format: ext4\n    source: x\n",
            )
            .unwrap_err();

        assert!(error.to_string().contains("'../data'"), "{error}");
    }
}
