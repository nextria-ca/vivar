//! `pyproject.toml` handling: project discovery, vivar defaults, and policy checks.

use anyhow::{anyhow, bail, Context, Result};
use std::fs;
use std::path::{Path, PathBuf};
use toml_edit::{value, Array, DocumentMut, Item, Table};

pub const PYPROJECT: &str = "pyproject.toml";

/// Writes `pyproject.toml`, `.python-version` and the vivar defaults for a new
/// project. A library also gets a build backend and a `src/<package>/` layout,
/// which is what `vivar build` needs.
/// The shapes `vivar init` knows how to lay out.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Template {
    /// A plain application: pyproject, pin, env.
    App,
    /// A package: build backend and a src/<package>/ layout.
    Library,
    /// A package with an entry point and a `serve` task.
    Service,
    /// Notebooks: ipykernel and jupyterlab, a notebooks/ directory, a `lab` task.
    Notebook,
}

pub fn init_files(root: &Path, name: &str, version: [u32; 3], template: Template) -> Result<()> {
    let [major, minor, _] = version;
    let lib = matches!(template, Template::Library | Template::Service);
    let mut doc = DocumentMut::new();
    let mut project = Table::new();
    project["name"] = value(name);
    project["version"] = value("0.1.0");
    project["requires-python"] = value(format!(">={major}.{minor}"));
    let mut deps = Array::new();
    if template == Template::Notebook {
        deps.push("ipykernel");
        deps.push("jupyterlab");
    }
    project["dependencies"] = value(deps);
    doc["project"] = Item::Table(project);
    if lib {
        let mut build = Table::new();
        let mut requires = Array::new();
        requires.push("hatchling");
        build["requires"] = value(requires);
        build["build-backend"] = value("hatchling.build");
        doc["build-system"] = Item::Table(build);
        // `acme.widgets` → src/acme/widgets/, each level a package; hatchling
        // is told the top-level directory since it wouldn't guess a hierarchy.
        let module = name.replace('-', "_");
        let mut package = root.join("src");
        for part in module.split('.') {
            package = package.join(part);
            fs::create_dir_all(&package)?;
            let init = package.join("__init__.py");
            if !init.exists() {
                fs::write(init, "")?;
            }
        }
        let top = module.split('.').next().unwrap_or(&module);
        let mut packages = Array::new();
        packages.push(format!("src/{top}"));
        let mut wheel = Table::new();
        wheel["packages"] = value(packages);
        let mut targets = Table::new();
        targets.set_implicit(true);
        targets["wheel"] = Item::Table(wheel);
        let mut build_cfg = Table::new();
        build_cfg.set_implicit(true);
        build_cfg["targets"] = Item::Table(targets);
        let mut hatch = Table::new();
        hatch.set_implicit(true);
        hatch["build"] = Item::Table(build_cfg);
        let mut tool = Table::new();
        tool.set_implicit(true);
        tool["hatch"] = Item::Table(hatch);
        doc["tool"] = Item::Table(tool);
        if template == Template::Service {
            // `python -m <package>` runs it; `vivar run serve` is the task.
            let main = root.join("src").join(top).join("__main__.py");
            if !main.exists() {
                fs::write(
                    &main,
                    format!(
                        "\"\"\"Entry point: `vivar run serve` or `python -m {top}`.\"\"\"\n\n\ndef main() -> None:\n    print(\"{name} is running\")\n\n\nif __name__ == \"__main__\":\n    main()\n"
                    ),
                )?;
            }
            let mut scripts = Table::new();
            scripts["serve"] = value(format!("python -m {top}"));
            let mut vivar = Table::new();
            vivar.set_implicit(true);
            vivar["scripts"] = Item::Table(scripts);
            doc["tool"]["vivar"] = Item::Table(vivar);
        }
    }
    if template == Template::Notebook {
        fs::create_dir_all(root.join("notebooks"))?;
        let keep = root.join("notebooks").join(".gitkeep");
        if !keep.exists() {
            fs::write(keep, "")?;
        }
        let mut scripts = Table::new();
        scripts["lab"] = value("jupyter lab notebooks");
        let mut vivar = Table::new();
        vivar.set_implicit(true);
        vivar["scripts"] = Item::Table(scripts);
        let mut tool = Table::new();
        tool.set_implicit(true);
        tool["vivar"] = Item::Table(vivar);
        doc["tool"] = Item::Table(tool);
    }
    fs::write(root.join(PYPROJECT), doc.to_string())?;
    fs::write(root.join(".python-version"), format!("{major}.{minor}\n"))?;
    write_defaults(root)
}

/// `12.4` → `cu124`, `cpu` → `cpu`, `rocm6.2` → `rocm6.2`, `cu124` → `cu124`.
pub fn pytorch_variant_tag(spec: &str) -> String {
    let spec = spec.trim().to_lowercase();
    if spec == "cpu" || spec.starts_with("rocm") || spec.starts_with("cu") {
        spec
    } else {
        format!("cu{}", spec.replace('.', ""))
    }
}

/// Routes `packages` to the PyTorch index for a variant (`cu124`, `cpu`,
/// `rocm6.2`): an explicit `[[tool.uv.index]]` plus `[tool.uv.sources]`
/// entries, so uv (and anyone without vivar) resolves them from there and
/// nothing else from it. With `group`, the source only applies inside that
/// dependency group, which is how profiles coexist.
pub fn route_to_pytorch_index(
    root: &Path,
    packages: &[String],
    variant: &str,
    group: Option<&str>,
) -> Result<()> {
    let tag = pytorch_variant_tag(variant);
    let index_name = format!("pytorch-{tag}");
    let path = root.join(PYPROJECT);
    let mut doc: DocumentMut = fs::read_to_string(&path)?.parse()?;
    let tool = top_table(&mut doc, "tool")?;
    let uv = child_table(tool, "uv")?;

    let indexes = uv
        .entry("index")
        .or_insert(Item::ArrayOfTables(toml_edit::ArrayOfTables::new()))
        .as_array_of_tables_mut()
        .context("`tool.uv.index` is not an array of tables")?;
    if !indexes
        .iter()
        .any(|t| t.get("name").and_then(Item::as_str) == Some(&index_name))
    {
        let mut index = Table::new();
        index["name"] = value(&index_name);
        index["url"] = value(format!("https://download.pytorch.org/whl/{tag}"));
        index["explicit"] = value(true);
        indexes.push(index);
    }
    let sources = child_table(uv, "sources")?;
    for package in packages {
        let name = normalize(requirement_name(package));
        let mut source = toml_edit::InlineTable::new();
        source.insert("index", index_name.as_str().into());
        match group {
            None => sources[&name] = value(source),
            Some(group) => {
                source.insert("group", group.into());
                // Profiles stack: keep the other groups' entries for this package.
                let mut list = sources
                    .get(&name)
                    .and_then(Item::as_array)
                    .cloned()
                    .unwrap_or_default();
                list.retain(|v| {
                    v.as_inline_table()
                        .and_then(|t| t.get("group"))
                        .and_then(|g| g.as_str())
                        != Some(group)
                });
                list.push(source);
                sources[&name] = value(list);
            }
        }
    }
    fs::write(&path, doc.to_string()).with_context(|| format!("writing {}", path.display()))
}

/// Registers `name` as a profile: a dependency group whose members come from
/// the matching PyTorch index, mutually exclusive with the other profiles.
/// The packages themselves are added with `uv add --group` afterwards.
pub fn declare_profile(root: &Path, name: &str, packages: &[String]) -> Result<()> {
    route_to_pytorch_index(root, packages, name, Some(name))?;
    let path = root.join(PYPROJECT);
    let mut doc: DocumentMut = fs::read_to_string(&path)?.parse()?;
    let tool = top_table(&mut doc, "tool")?;
    let vivar = child_table(tool, "vivar")?;
    let mut profiles: Vec<String> = vivar
        .get("profiles")
        .and_then(Item::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    if !profiles.iter().any(|p| p == name) {
        profiles.push(name.to_owned());
    }
    let mut list = Array::new();
    for p in &profiles {
        list.push(p.as_str());
    }
    vivar["profiles"] = value(list);

    // uv must know the groups exclude each other, or it resolves them together.
    // Only the set made of profile groups is ours; other conflict sets stay.
    let uv = child_table(tool, "uv")?;
    let mut conflicts: Array = uv
        .get("conflicts")
        .and_then(Item::as_array)
        .cloned()
        .unwrap_or_default();
    let is_profile_set = |v: &toml_edit::Value| {
        v.as_array().is_some_and(|set| {
            set.iter().all(|m| {
                m.as_inline_table()
                    .and_then(|t| t.get("group"))
                    .and_then(|g| g.as_str())
                    .is_some_and(|g| profiles.iter().any(|p| p == g))
            })
        })
    };
    conflicts.retain(|v| !is_profile_set(v));
    if profiles.len() > 1 {
        let mut set = Array::new();
        for p in &profiles {
            let mut t = toml_edit::InlineTable::new();
            t.insert("group", p.as_str().into());
            set.push(t);
        }
        conflicts.push(set);
    }
    if conflicts.is_empty() {
        uv.remove("conflicts");
    } else {
        uv["conflicts"] = value(conflicts);
    }
    fs::write(&path, doc.to_string()).with_context(|| format!("writing {}", path.display()))
}

/// Pins a Python series: `.python-version` in `pin_dir` (the environment's
/// root) and the `>=` floor of `requires-python` in `pyproject_dir`, leaving
/// any other clauses (`<3.14`, `!=3.12.1`) in place.
pub fn pin_python(pin_dir: &Path, pyproject_dir: &Path, version: [u32; 3]) -> Result<()> {
    let [major, minor, _] = version;
    fs::write(
        pin_dir.join(".python-version"),
        format!("{major}.{minor}\n"),
    )?;
    let path = pyproject_dir.join(PYPROJECT);
    let mut doc: DocumentMut = fs::read_to_string(&path)?.parse()?;
    if let Some(project) = doc.get_mut("project").and_then(Item::as_table_mut) {
        if let Some(current) = project.get("requires-python").and_then(Item::as_str) {
            let mut clauses: Vec<String> = current
                .split(',')
                .map(str::trim)
                .filter(|c| !c.is_empty() && !c.starts_with(">="))
                .map(str::to_owned)
                .collect();
            clauses.insert(0, format!(">={major}.{minor}"));
            project["requires-python"] = value(clauses.join(", "));
        }
    }
    fs::write(&path, doc.to_string())?;
    Ok(())
}

/// Adds PEP 621 `[project]` metadata to a pyproject.toml that lacks it (a
/// poetry project being imported), keeping everything else in the file.
pub fn ensure_pep621(root: &Path, name: &str, python: Option<&str>) -> Result<()> {
    let path = root.join(PYPROJECT);
    let mut doc: DocumentMut = fs::read_to_string(&path)?.parse()?;
    if doc.get("project").is_some() {
        return Ok(());
    }
    let poetry = doc.get("tool").and_then(|t| t.get("poetry"));
    let version = poetry
        .and_then(|p| p.get("version"))
        .and_then(Item::as_str)
        .unwrap_or("0.1.0")
        .to_owned();
    let description = poetry
        .and_then(|p| p.get("description"))
        .and_then(Item::as_str)
        .map(str::to_owned);
    let mut project = Table::new();
    project["name"] = value(name);
    project["version"] = value(version);
    if let Some(d) = description {
        project["description"] = value(d);
    }
    if let Some(py) = python {
        project["requires-python"] = value(format!(">={py}"));
    }
    project["dependencies"] = value(Array::new());
    doc["project"] = Item::Table(project);
    fs::write(&path, doc.to_string()).with_context(|| format!("writing {}", path.display()))
}

/// Adds a requirement to `[project] dependencies` or a dependency group,
/// replacing an existing entry for the same package.
pub fn add_dependency(root: &Path, requirement: &str, group: Option<&str>) -> Result<()> {
    let path = root.join(PYPROJECT);
    let mut doc: DocumentMut = fs::read_to_string(&path)?.parse()?;
    let name = normalize(requirement_name(requirement));
    let array = dependency_array(&mut doc, group)?;
    array.retain(|v| {
        v.as_str()
            .map(|r| normalize(requirement_name(r)) != name)
            .unwrap_or(true)
    });
    array.push(requirement);
    tidy_array(array);
    fs::write(&path, doc.to_string()).with_context(|| format!("writing {}", path.display()))
}

/// Points `name` at a local file or directory through `[tool.uv.sources]`
/// (`{ path = "…" }`, plus `editable = true` when asked), replacing any
/// earlier entry for the package.
pub fn add_path_source(root: &Path, name: &str, rel: &str, editable: bool) -> Result<()> {
    let path = root.join(PYPROJECT);
    let mut doc: DocumentMut = fs::read_to_string(&path)?.parse()?;
    let tool = top_table(&mut doc, "tool")?;
    let uv = child_table(tool, "uv")?;
    let sources = child_table(uv, "sources")?;
    let mut source = toml_edit::InlineTable::new();
    source.insert("path", rel.into());
    if editable {
        source.insert("editable", true.into());
    }
    sources[&normalize(name)] = value(source);
    fs::write(&path, doc.to_string()).with_context(|| format!("writing {}", path.display()))
}

/// Declares native (conda) dependencies: `name` or `name <spec>` each, into
/// `[tool.vivar] native-dependencies`, replacing earlier entries by name.
pub fn add_native(root: &Path, specs: &[String]) -> Result<()> {
    let path = root.join(PYPROJECT);
    let mut doc: DocumentMut = fs::read_to_string(&path)?.parse()?;
    let tool = top_table(&mut doc, "tool")?;
    let vivar = child_table(tool, "vivar")?;
    let table = child_table(vivar, "native-dependencies")?;
    for spec in specs {
        let (name, version) = spec
            .trim()
            .split_once(char::is_whitespace)
            .map(|(n, v)| (n, v.trim()))
            .unwrap_or((spec.trim(), "*"));
        // `name=1.2` and `name==1.2` forms spell the version after the name.
        let (name, version) = match name.split_once('=') {
            Some((n, v)) if version == "*" && !v.is_empty() => (n, v.trim_start_matches('=')),
            _ => (name, version),
        };
        let name = name.to_lowercase();
        let version = if version.is_empty() { "*" } else { version };
        let valid = !name.is_empty()
            && !name.starts_with('_')
            && crate::condaspec::MatchSpec::parse(&format!("{name} {version}")).is_ok();
        if !valid {
            bail!(
                "{spec:?} is not a conda package spec (name, or name followed by a version spec)"
            );
        }
        table[&name] = value(version);
    }
    fs::write(&path, doc.to_string()).with_context(|| format!("writing {}", path.display()))
}

/// Drops native dependencies by name. Returns the names that were not declared.
pub fn remove_native(root: &Path, names: &[String]) -> Result<Vec<String>> {
    let path = root.join(PYPROJECT);
    let mut doc: DocumentMut = fs::read_to_string(&path)?.parse()?;
    let mut missing = Vec::new();
    let table = doc
        .get_mut("tool")
        .and_then(Item::as_table_like_mut)
        .and_then(|t| t.get_mut("vivar"))
        .and_then(Item::as_table_like_mut)
        .and_then(|v| v.get_mut("native-dependencies"))
        .and_then(Item::as_table_like_mut);
    match table {
        Some(table) => {
            for n in names {
                let key = table
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case(n))
                    .map(|(k, _)| k.to_owned());
                match key {
                    Some(k) => {
                        table.remove(&k);
                    }
                    None => missing.push(n.clone()),
                }
            }
        }
        None => missing.extend(names.iter().cloned()),
    }
    fs::write(&path, doc.to_string()).with_context(|| format!("writing {}", path.display()))?;
    Ok(missing)
}

/// Drops the `[tool.uv.sources]` entry for `name`, if any.
pub fn remove_source(root: &Path, name: &str) -> Result<()> {
    let path = root.join(PYPROJECT);
    let mut doc: DocumentMut = fs::read_to_string(&path)?.parse()?;
    let name = normalize(name);
    // `Item::get_mut` would insert what it does not find; the table-level
    // lookups do not.
    fn uv_table(doc: &mut DocumentMut) -> Option<&mut dyn toml_edit::TableLike> {
        doc.get_mut("tool")
            .and_then(Item::as_table_like_mut)
            .and_then(|t| t.get_mut("uv"))
            .and_then(Item::as_table_like_mut)
    }
    let mut emptied = false;
    if let Some(sources) = uv_table(&mut doc)
        .and_then(|u| u.get_mut("sources"))
        .and_then(Item::as_table_like_mut)
    {
        let key = sources
            .iter()
            .find(|(k, _)| normalize(k) == name)
            .map(|(k, _)| k.to_owned());
        if let Some(k) = key {
            sources.remove(&k);
        }
        emptied = sources.is_empty();
    }
    if emptied {
        if let Some(uv) = uv_table(&mut doc) {
            uv.remove("sources");
        }
    }
    fs::write(&path, doc.to_string()).with_context(|| format!("writing {}", path.display()))
}

/// `to` relative to the directory `from`, with forward slashes (`../x/y`).
pub fn relative_path(from: &Path, to: &Path) -> String {
    // Both sides resolved the same way, or a symlinked temp dir (macOS's
    // `/var` → `/private/var`) makes two spellings of one tree look unrelated.
    let settle = |p: &Path| {
        fs::canonicalize(p)
            .or_else(|_| std::path::absolute(p))
            .unwrap_or_else(|_| p.to_path_buf())
    };
    let from = settle(from);
    let to = settle(to);
    let mut base = from.clone();
    let mut up = 0;
    loop {
        if let Ok(rest) = to.strip_prefix(&base) {
            let rest = rest.to_string_lossy().replace('\\', "/");
            return match (up, rest.is_empty()) {
                (0, true) => ".".to_owned(),
                (0, false) => rest,
                (_, true) => "../".repeat(up).trim_end_matches('/').to_owned(),
                (_, false) => format!("{}{rest}", "../".repeat(up)),
            };
        }
        if !base.pop() {
            return to.to_string_lossy().replace('\\', "/");
        }
        up += 1;
    }
}

/// Removes a package from `[project] dependencies` and every group.
pub fn remove_dependency(root: &Path, package: &str) -> Result<bool> {
    let path = root.join(PYPROJECT);
    let mut doc: DocumentMut = fs::read_to_string(&path)?.parse()?;
    let name = normalize(package);
    let mut found = false;
    let mut strip = |arr: &mut Array| {
        let before = arr.len();
        arr.retain(|v| {
            v.as_str()
                .map(|r| normalize(requirement_name(r)) != name)
                .unwrap_or(true)
        });
        found |= arr.len() != before;
        tidy_array(arr);
    };
    if let Some(a) = doc
        .get_mut("project")
        .and_then(|p| p.get_mut("dependencies"))
        .and_then(Item::as_array_mut)
    {
        strip(a);
    }
    if let Some(t) = doc
        .get_mut("project")
        .and_then(|p| p.get_mut("optional-dependencies"))
        .and_then(Item::as_table_like_mut)
    {
        for (_, item) in t.iter_mut() {
            if let Some(a) = item.as_array_mut() {
                strip(a);
            }
        }
    }
    if let Some(t) = doc
        .get_mut("dependency-groups")
        .and_then(Item::as_table_like_mut)
    {
        for (_, item) in t.iter_mut() {
            if let Some(a) = item.as_array_mut() {
                strip(a);
            }
        }
    }
    fs::write(&path, doc.to_string())?;
    Ok(found)
}

fn dependency_array<'a>(doc: &'a mut DocumentMut, group: Option<&str>) -> Result<&'a mut Array> {
    match group {
        None => {
            let project = doc
                .entry("project")
                .or_insert(Item::Table(Table::new()))
                .as_table_mut()
                .context("`project` is not a table")?;
            let item = project.entry("dependencies").or_insert(value(Array::new()));
            item.as_array_mut()
                .context("`project.dependencies` is not an array")
        }
        Some(g) => {
            let groups = doc
                .entry("dependency-groups")
                .or_insert(Item::Table(Table::new()))
                .as_table_mut()
                .context("`dependency-groups` is not a table")?;
            let item = groups.entry(g).or_insert(value(Array::new()));
            item.as_array_mut()
                .context("dependency group is not an array")
        }
    }
}

/// One entry per line, as uv formats them.
fn tidy_array(arr: &mut Array) {
    for v in arr.iter_mut() {
        v.decor_mut().set_prefix("\n    ");
        v.decor_mut().set_suffix("");
    }
    arr.set_trailing("\n");
    arr.set_trailing_comma(true);
}

/// A valid project name derived from the directory name.
pub fn default_name(root: &Path) -> String {
    let raw = root
        .file_name()
        .map(|n| n.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    let name: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let name = name.trim_matches(|c| c == '-' || c == '.');
    if name.is_empty() {
        "project".to_owned()
    } else {
        name.to_owned()
    }
}

/// Settings read from `[tool.vivar.policy]`, merged with the org policy file
/// (`VIVAR_POLICY`, else `<config dir>/vivar/policy.toml`, else `/etc/vivar/policy.toml`).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Policy {
    /// Normalized package names that `vivar add`/`lock`/`sync`/`run` refuse.
    pub deny: Vec<String>,
    /// Package index to use instead of PyPI: an internal mirror URL, or a local
    /// directory of wheels (an offline wheelhouse).
    pub index_url: Option<String>,
    /// SPDX identifiers every installed package must satisfy. `None` means no
    /// check; an empty list (two policies with nothing in common) allows nothing.
    pub allow_licenses: Option<Vec<String>>,
    /// Normalized package names exempt from the license check.
    pub license_exceptions: Vec<String>,
    /// Every locked package must be a hashed registry artifact from `index-url`.
    pub require_hashes: bool,
    /// Refuse source distributions: wheels only (air-gapped boxes have no compilers).
    pub require_wheels: bool,
    /// `vivar run`/`shell` set the variables that silence ML-library telemetry.
    pub telemetry_off: bool,
    /// `vivar run`/`shell` tell Hugging Face, uv and friends not to touch the network.
    pub offline: bool,
    /// `unpack` refuses bundles that aren't authenticated with a trusted key.
    pub require_signed_bundles: bool,
    /// Hex Ed25519 public keys whose bundle signatures `unpack` accepts.
    pub trusted_keys: Vec<String>,
    /// conda channels (names or URLs) that native dependencies may not come
    /// from. Anaconda's `defaults` (and `repo.anaconda.com`) are always
    /// blocked unless `allow-anaconda-defaults` says otherwise.
    pub blocked_channels: Vec<String>,
    /// Lifts the block on Anaconda's commercial channels (a license is needed).
    pub allow_anaconda_defaults: Option<bool>,
    /// Where channels named by name live: an internal mirror, else
    /// `https://conda.anaconda.org`.
    pub conda_url: Option<String>,
    /// Hosts, besides the index's own, that a locked index may hand
    /// artifacts out from (a CDN in front of a mirror). PyPI's
    /// files.pythonhosted.org is always one of pypi.org's.
    pub artifact_hosts: Vec<String>,
    /// Set by an administrator's policy: its `index-url`, `conda-url`,
    /// `allow-anaconda-defaults` and `trusted-keys` beat every layer under
    /// it, and the verifier trusts no key the policy doesn't name (no
    /// `VIVAR_TRUSTED_KEYS`, no `bundle.pub` of the machine's own).
    pub locked: bool,
}

impl Policy {
    /// Environment variables `run` and `shell` add under this policy.
    pub fn runtime_env(&self) -> Vec<(&'static str, &'static str)> {
        let mut vars = Vec::new();
        if self.telemetry_off {
            vars.extend([
                ("HF_HUB_DISABLE_TELEMETRY", "1"),
                ("DISABLE_TELEMETRY", "1"),
                ("DO_NOT_TRACK", "1"),
                ("GRADIO_ANALYTICS_ENABLED", "False"),
                ("SCARF_NO_ANALYTICS", "true"),
                ("WANDB_DISABLE_GIT", "true"),
            ]);
        }
        if self.offline {
            vars.extend([
                ("HF_HUB_OFFLINE", "1"),
                ("TRANSFORMERS_OFFLINE", "1"),
                ("HF_DATASETS_OFFLINE", "1"),
                ("UV_OFFLINE", "1"),
                ("PIP_NO_INDEX", "1"),
                ("WANDB_MODE", "offline"),
            ]);
        }
        vars
    }
}

impl Policy {
    /// Refuses requirements whose package name is on the deny list.
    pub fn check_deny<S: AsRef<str>>(&self, reqs: &[S]) -> Result<()> {
        let blocked: Vec<&str> = reqs
            .iter()
            .map(AsRef::as_ref)
            .filter(|r| self.deny.contains(&normalize(requirement_name(r))))
            .collect();
        if !blocked.is_empty() {
            bail!(
                "blocked by [tool.vivar.policy] deny list: {}",
                blocked.join(", ")
            );
        }
        // A direct reference (`pkg @ https://...`, a git URL, a local
        // archive) names its own source; under a locked index only the
        // index may supply packages, wherever the requirement is written
        // (a project, a tool, a script's inline metadata).
        if let Some(index) = self.index_url.as_deref().filter(|_| self.locked) {
            if let Some(direct) = reqs.iter().map(AsRef::as_ref).find(|r| r.contains('@')) {
                bail!(
                    "{direct:?} is a direct reference, which the locked policy index {index} does not allow"
                );
            }
        }
        Ok(())
    }

    fn from_table(table: Option<&Item>, base: &Path) -> Policy {
        let list = |key: &str| -> Vec<String> {
            table
                .and_then(|p| p.get(key))
                .and_then(Item::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str())
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default()
        };
        let index_url = table
            .and_then(|p| p.get("index-url"))
            .and_then(Item::as_str)
            .map(|s| match s.contains("://") {
                true => s.to_owned(),
                // A wheelhouse directory, relative to the file if not absolute.
                false => base.join(s).to_string_lossy().into_owned(),
            });
        let allow_licenses = table
            .and_then(|p| p.get("allow-licenses"))
            .is_some()
            .then(|| list("allow-licenses"));
        Policy {
            deny: list("deny").iter().map(|s| normalize(s)).collect(),
            index_url,
            allow_licenses,
            license_exceptions: list("license-exceptions")
                .iter()
                .map(|s| normalize(s))
                .collect(),
            require_hashes: table
                .and_then(|p| p.get("require-hashes"))
                .and_then(Item::as_bool)
                .unwrap_or(false),
            require_wheels: table
                .and_then(|p| p.get("require-wheels"))
                .and_then(Item::as_bool)
                .unwrap_or(false),
            telemetry_off: table
                .and_then(|p| p.get("telemetry"))
                .and_then(Item::as_str)
                .is_some_and(|v| v.eq_ignore_ascii_case("off")),
            offline: table
                .and_then(|p| p.get("network"))
                .and_then(Item::as_str)
                .is_some_and(|v| v.eq_ignore_ascii_case("offline")),
            require_signed_bundles: table
                .and_then(|p| p.get("require-signed-bundles"))
                .and_then(Item::as_bool)
                .unwrap_or(false),
            trusted_keys: list("trusted-keys"),
            blocked_channels: list("blocked-channels"),
            allow_anaconda_defaults: table
                .and_then(|p| p.get("allow-anaconda-defaults"))
                .and_then(Item::as_bool),
            conda_url: table
                .and_then(|p| p.get("conda-url"))
                .and_then(Item::as_str)
                .map(|s| s.trim_end_matches('/').to_owned()),
            artifact_hosts: list("artifact-hosts")
                .iter()
                .map(|h| h.trim().to_lowercase())
                .collect(),
            locked: table
                .and_then(|p| p.get("locked"))
                .and_then(Item::as_bool)
                .unwrap_or(false),
        }
    }

    /// Org policy on top of a project's: denies add up, `require-hashes` is
    /// sticky, license allowlists intersect, and the project's index wins
    /// (a wheelhouse may stand in for the mirror) unless the org policy is
    /// `locked`, when its index, conda mirror and trusted keys are the only
    /// ones.
    fn merge(mut self, org: Policy) -> Policy {
        for d in org.deny {
            if !self.deny.contains(&d) {
                self.deny.push(d);
            }
        }
        self.index_url = match org.locked {
            true => org.index_url.or(self.index_url),
            false => self.index_url.or(org.index_url),
        };
        self.allow_licenses = match (self.allow_licenses, org.allow_licenses) {
            (None, org) => org,
            (mine, None) => mine,
            (Some(mine), Some(org)) => Some(
                mine.into_iter()
                    .filter(|l| org.iter().any(|o| o.eq_ignore_ascii_case(l)))
                    .collect(),
            ),
        };
        self.license_exceptions.extend(org.license_exceptions);
        self.require_hashes |= org.require_hashes;
        self.require_wheels |= org.require_wheels;
        self.telemetry_off |= org.telemetry_off;
        self.offline |= org.offline;
        self.require_signed_bundles |= org.require_signed_bundles;
        if org.locked {
            self.trusted_keys = org.trusted_keys;
            self.artifact_hosts = org.artifact_hosts;
        } else {
            for k in org.trusted_keys {
                if !self.trusted_keys.contains(&k) {
                    self.trusted_keys.push(k);
                }
            }
            for h in org.artifact_hosts {
                if !self.artifact_hosts.contains(&h) {
                    self.artifact_hosts.push(h);
                }
            }
        }
        for c in org.blocked_channels {
            if !self.blocked_channels.contains(&c) {
                self.blocked_channels.push(c);
            }
        }
        // The org's word on Anaconda's channels is final when it gives one.
        self.allow_anaconda_defaults = org.allow_anaconda_defaults.or(self.allow_anaconda_defaults);
        self.conda_url = match org.locked {
            true => org.conda_url.or(self.conda_url),
            false => self.conda_url.or(org.conda_url),
        };
        self.locked |= org.locked;
        self
    }

    /// Whether native dependencies may come from `channel` (a name or URL):
    /// Anaconda's commercial channels and `blocked-channels` are refused.
    pub fn check_channel(&self, channel: &str) -> Result<()> {
        let name = channel.trim_end_matches('/');
        // A channel is a name or a plain URL: no `..`/`.` segments, query,
        // fragment or escapes, which could resolve to somewhere else than
        // the path says (curl normalizes `..` away).
        if !plain_url(name) {
            bail!("channel {channel:?} is not a plain channel name or URL");
        }
        let short = name.rsplit('/').next().unwrap_or(name).to_lowercase();
        let anaconda = matches!(
            short.as_str(),
            "defaults" | "main" | "anaconda" | "r" | "msys2" | "pro"
        ) || name.contains("repo.anaconda.com")
            || name.contains("repo.continuum.io");
        if anaconda && !self.allow_anaconda_defaults.unwrap_or(false) {
            bail!(
                "channel {channel:?} is Anaconda's commercial repository, which needs a paid license at Nextria's size; use conda-forge, or set `allow-anaconda-defaults = true` in policy knowingly"
            );
        }
        if self
            .blocked_channels
            .iter()
            .any(|b| b.eq_ignore_ascii_case(name) || b.eq_ignore_ascii_case(&short))
        {
            bail!("channel {channel:?} is blocked by policy (blocked-channels)");
        }
        // A locked mirror is where every channel lives; a URL elsewhere
        // would fetch around it.
        if let Some(mirror) = self.conda_url.as_deref().filter(|_| self.locked) {
            if name.contains("://") && !under(name, mirror) {
                bail!(
                    "channel {channel:?} is outside the locked conda mirror {mirror}; name the channel instead"
                );
            }
        }
        Ok(())
    }

    /// Whether a native package may be fetched from `url`: under a locked
    /// mirror, only from below it (a lock's records name their own URLs).
    pub fn check_package_url(&self, url: &str) -> Result<()> {
        // Only a locked mirror confines package URLs; elsewhere a channel's
        // CDN may sign them with query strings and redirect as it likes.
        let Some(mirror) = self.conda_url.as_deref().filter(|_| self.locked) else {
            return Ok(());
        };
        if !plain_url(url) {
            bail!("package URL {url:?} is not a plain URL");
        }
        if !under(url, mirror) {
            bail!("package URL {url} is outside the locked conda mirror {mirror}");
        }
        Ok(())
    }

    /// Under a locked policy with an index, the only package sources a
    /// project may declare: that index (by `[[tool.uv.index]]`, if at all)
    /// and local paths. Another index, git or a URL would install from
    /// elsewhere.
    pub fn check_sources(&self, project: &Project, removed: &[String]) -> Result<()> {
        let Some(index) = self.index_url.as_deref().filter(|_| self.locked) else {
            return Ok(());
        };
        let file = project.root.join(PYPROJECT);
        for i in project.uv_indexes() {
            if !(is_remote(index) && same_url(&i.url, index)) {
                bail!(
                    "[[tool.uv.index]] {} in {} is not the locked policy index {index}",
                    i.url,
                    file.display()
                );
            }
        }
        for (name, sources) in project.uv_sources() {
            if removed.iter().any(|r| normalize(r) == normalize(&name)) {
                continue;
            }
            for s in sources {
                let what = match &s.kind {
                    SourceKind::Git { url, .. } => format!("git {url}"),
                    SourceKind::Url { url, .. } => format!("URL {url}"),
                    _ => continue,
                };
                bail!(
                    "[tool.uv.sources] routes {name} to {what} in {}, which the locked policy index {index} does not allow",
                    file.display()
                );
            }
        }
        Ok(())
    }
}

impl Policy {
    /// The lock a sync installs from, against `require-hashes` and a locked
    /// index: every dependency a hashed registry artifact (`require-hashes`),
    /// and nothing from another registry, git or a URL (either). `project`
    /// tells the project's own members from editable checkouts elsewhere;
    /// a tool environment has none.
    pub fn check_lock(&self, project: Option<&Project>, lock: &crate::lock::Lock) -> Result<()> {
        let locked = self.locked && self.index_url.is_some();
        if !self.require_hashes && !locked {
            return Ok(());
        }
        let root = project.map(Project::venv_root);
        let tree = root.and_then(|r| fs::canonicalize(r).ok());
        let mut bad = Vec::new();
        for p in &lock.packages {
            // The project and its workspace members are the code being
            // locked, not dependencies; an editable checkout from elsewhere
            // is a dependency.
            let own = p.source_kind == "virtual"
                || (p.source_kind == "editable"
                    && match (root, &tree) {
                        (Some(root), Some(tree)) => fs::canonicalize(root.join(&p.source))
                            .map(|path| path.starts_with(tree))
                            .unwrap_or(false),
                        _ => false,
                    });
            if own {
                continue;
            }
            let local = matches!(p.source_kind.as_str(), "path" | "directory" | "editable");
            if p.source_kind != "registry" && (self.require_hashes || !local) {
                bad.push(format!(
                    "{} {} comes from a {} source",
                    p.name, p.version, p.source_kind
                ));
            } else if p.source_kind != "registry" {
                continue;
            } else if self.require_hashes && !p.hashed {
                bad.push(format!("{} {} has unhashed artifacts", p.name, p.version));
            } else if let Some(index) = self.index_url.as_deref().filter(|i| is_remote(i)) {
                if !same_url(&p.source, index) {
                    bad.push(format!(
                        "{} {} comes from {} instead of {index}",
                        p.name, p.version, p.source
                    ));
                } else if locked {
                    // The registry label is the lock's word; the artifacts
                    // must actually be served by that index's host.
                    let foreign = p
                        .wheels
                        .iter()
                        .chain(p.sdist.iter())
                        .find(|a| !self.artifact_allowed(&a.url, index));
                    if let Some(a) = foreign {
                        bad.push(format!(
                            "{} {} has an artifact outside {index}: {}",
                            p.name, p.version, a.url
                        ));
                    }
                }
            }
        }
        if bad.is_empty() {
            Ok(())
        } else {
            let which = if self.require_hashes {
                "require-hashes"
            } else {
                "locked index"
            };
            bail!("{which} policy violated:\n  {}", bad.join("\n  "))
        }
    }

    /// Whether the policy pins every package source: a locked policy with
    /// an index (a URL or a wheelhouse).
    pub fn locked_index(&self) -> bool {
        self.locked && self.index_url.is_some()
    }

    /// Whether a locked index may serve an artifact from `url`: the index's
    /// own origin, PyPI's file host for pypi.org, or `artifact-hosts`.
    fn artifact_allowed(&self, url: &str, index: &str) -> bool {
        crate::index::artifact_allowed(url, index, &self.artifact_hosts)
    }

    /// Whether a package artifact may be downloaded from `url` (redirect
    /// targets included): anything without a locked index; under one, the
    /// allowed hosts; under a locked wheelhouse, nothing at all.
    pub fn allows_download(&self, url: &str) -> bool {
        if !self.locked_index() {
            return true;
        }
        match self.index_url.as_deref().filter(|i| is_remote(i)) {
            Some(index) => self.artifact_allowed(url, index),
            None => false,
        }
    }

    /// `allows_download` for native (conda) packages: under a locked
    /// mirror, only from below it.
    pub fn allows_native_download(&self, url: &str) -> bool {
        self.check_package_url(url).is_ok()
    }

    /// Whether native downloads are confined at all: a locked policy with
    /// a conda mirror. Otherwise curl keeps its own configuration
    /// (proxies, client certificates) and follows redirects itself.
    pub fn locked_mirror(&self) -> bool {
        self.locked && self.conda_url.is_some()
    }
}

/// An index URL that names a server, not a local wheelhouse (`file://`
/// URLs and plain paths are directories of wheels).
fn is_remote(index: &str) -> bool {
    index.contains("://") && !index.starts_with("file://")
}

/// A name or URL whose path means what it says: no `.`/`..` segments,
/// query, fragment, escapes or backslashes in the path. Userinfo (a
/// mirror's credentials, often percent-encoded) is not the path.
fn plain_url(s: &str) -> bool {
    let after_scheme = s.split_once("://").map_or(s, |(_, rest)| rest);
    let path = match after_scheme.split_once('/') {
        Some((_authority, path)) if s.contains("://") => path,
        _ if s.contains("://") => "",
        _ => after_scheme,
    };
    !path.split('/').any(|seg| seg == "." || seg == "..") && !path.contains(['?', '#', '%', '\\'])
}

fn same_url(a: &str, b: &str) -> bool {
    a.trim_end_matches('/') == b.trim_end_matches('/')
}

/// Whether `url` is `base` or lives below it.
fn under(url: &str, base: &str) -> bool {
    let base = base.trim_end_matches('/');
    same_url(url, base) || url.starts_with(&format!("{base}/"))
}

impl Policy {
    /// The base URL for a channel: a URL as is, a name under `conda-url`
    /// (or conda.anaconda.org).
    pub fn channel_url(&self, channel: &str) -> String {
        if channel.contains("://") {
            return channel.trim_end_matches('/').to_owned();
        }
        format!(
            "{}/{}",
            self.conda_url
                .as_deref()
                .unwrap_or("https://conda.anaconda.org"),
            channel.trim_matches('/')
        )
    }
}

/// The machine-wide policy file an administrator installs: read whatever
/// the user's environment says, so `VIVAR_POLICY` can add to it but never
/// replace it. `/etc/vivar/policy.toml`; `%ProgramData%\vivar\policy.toml`
/// on Windows.
pub fn system_policy_path() -> PathBuf {
    #[cfg(windows)]
    {
        crate::dirs::program_data()
            .join("vivar")
            .join("policy.toml")
    }
    #[cfg(not(windows))]
    {
        PathBuf::from("/etc/vivar/policy.toml")
    }
}

/// Why the machine-wide policy file cannot be trusted to come from an
/// administrator, if it cannot: not root-owned, or writable by group or
/// others (the directory too, since a writable directory lets the file be
/// replaced). Only Unix ownership is checked.
pub fn system_policy_problem(path: &Path) -> Option<String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // The file and every directory above it, as named; a symlink at any
        // step must be root-owned itself and its target chain checked the
        // same way, since whoever owns a link decides where it points.
        fn check(path: &Path, depth: u32) -> Option<String> {
            if depth > 8 {
                return Some(format!("{} goes through too many symlinks", path.display()));
            }
            for p in path.ancestors() {
                let Ok(m) = fs::symlink_metadata(p) else {
                    continue;
                };
                let what = if p == path {
                    "policy file"
                } else {
                    "policy directory"
                };
                if m.uid() != 0 {
                    return Some(format!(
                        "{what} {} is owned by uid {}, not root",
                        p.display(),
                        m.uid()
                    ));
                }
                if m.file_type().is_symlink() {
                    let target = fs::read_link(p).ok()?;
                    let target = if target.is_absolute() {
                        target
                    } else {
                        p.parent().unwrap_or(Path::new("/")).join(target)
                    };
                    if let Some(problem) = check(&target, depth + 1) {
                        return Some(problem);
                    }
                } else if m.mode() & 0o022 != 0 {
                    return Some(format!(
                        "{what} {} is writable by group or others (mode {:o})",
                        p.display(),
                        m.mode() & 0o777
                    ));
                }
            }
            None
        }
        check(path, 0)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

/// The org-wide policy, if one is configured: the user's file
/// (`VIVAR_POLICY`, else the config directory's `policy.toml`) under the
/// system file, with the path of the first that exists. `[policy]` table,
/// same keys as a project's.
pub fn org_policy() -> Result<Option<(PathBuf, Policy)>> {
    let mut user = Vec::new();
    if let Some(p) = std::env::var_os("VIVAR_POLICY") {
        user.push(PathBuf::from(p));
    } else if let Ok(dir) = crate::dirs::config() {
        user.push(dir.join("policy.toml"));
    }
    org_policy_from(&user, &system_policy_path())
}

fn org_policy_from(user: &[PathBuf], system: &Path) -> Result<Option<(PathBuf, Policy)>> {
    let read = |path: &Path| -> Result<Policy> {
        let text =
            fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        let doc: DocumentMut = text
            .parse()
            .with_context(|| format!("parsing {}", path.display()))?;
        let base = path.parent().map(Path::to_path_buf).unwrap_or_default();
        Ok(Policy::from_table(doc.get("policy"), &base))
    };
    let mut found = None;
    for path in user {
        if path.is_file() {
            found = Some((path.clone(), read(path)?));
            break;
        }
    }
    if system.is_file() {
        let policy = read(system)?;
        found = Some(match found {
            Some((path, user)) => (path, user.merge(policy)),
            None => (system.to_path_buf(), policy),
        });
    }
    Ok(found)
}

/// `(dependencies, extras, groups)` as requirement strings.
pub type Sections = (
    Vec<String>,
    std::collections::BTreeMap<String, Vec<String>>,
    std::collections::BTreeMap<String, Vec<String>>,
);

/// One `[[tool.uv.index]]` entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UvIndex {
    pub name: Option<String>,
    pub url: String,
    /// Only packages routed to it by `[tool.uv.sources]` come from it.
    pub explicit: bool,
    /// Replaces PyPI as the index of last resort.
    pub default: bool,
}

/// A git reference a source asks for, as `[tool.uv.sources]` spells it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum GitRef {
    Rev(String),
    Tag(String),
    Branch(String),
}

impl GitRef {
    /// The query key uv writes it under.
    pub fn key(&self) -> &'static str {
        match self {
            GitRef::Rev(_) => "rev",
            GitRef::Tag(_) => "tag",
            GitRef::Branch(_) => "branch",
        }
    }

    pub fn value(&self) -> &str {
        match self {
            GitRef::Rev(v) | GitRef::Tag(v) | GitRef::Branch(v) => v,
        }
    }
}

/// Where a `[tool.uv.sources]` entry says a package comes from.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum SourceKind {
    /// A `[[tool.uv.index]]` by name.
    Index(String),
    /// A workspace member.
    Workspace,
    Git {
        url: String,
        reference: Option<GitRef>,
        subdirectory: Option<String>,
    },
    /// A wheel or source archive at a URL, built from `subdirectory` when given.
    Url {
        url: String,
        subdirectory: Option<String>,
    },
    /// A file or directory, as written: relative to the pyproject declaring it.
    Path {
        path: String,
        editable: Option<bool>,
    },
}

/// One `[tool.uv.sources]` entry: a source, and when it applies (a dependency
/// group, an extra of the project, an environment marker).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UvSource {
    pub kind: SourceKind,
    pub group: Option<String>,
    pub extra: Option<String>,
    pub marker: Option<String>,
    /// The directory of the pyproject that declares it.
    pub base: PathBuf,
}

impl UvSource {
    /// The group or extra this entry is specific to, if any.
    pub fn selector(&self) -> Option<Selector> {
        match (&self.group, &self.extra) {
            (Some(g), _) => Some(Selector::Group(g.clone())),
            (None, Some(e)) => Some(Selector::Extra(e.clone())),
            (None, None) => None,
        }
    }
}

/// One member of a `[tool.uv.conflicts]` set: a dependency group or an extra
/// of the project that excludes the others in its set (a profile).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Selector {
    Group(String),
    Extra(String),
}

impl Selector {
    pub fn name(&self) -> &str {
        match self {
            Selector::Group(n) | Selector::Extra(n) => n,
        }
    }

    pub fn is_group(&self) -> bool {
        matches!(self, Selector::Group(_))
    }
}

/// A `[tool.uv.sources]` value as a list of tables: one inline table, a
/// `[tool.uv.sources.pkg]` table, or an array of inline tables. `None` for
/// anything else.
fn source_entries(item: &Item) -> Option<Vec<toml_edit::InlineTable>> {
    if let Some(t) = item.as_table() {
        return Some(vec![t.clone().into_inline_table()]);
    }
    if let Some(t) = item.as_inline_table() {
        return Some(vec![t.clone()]);
    }
    if let Some(a) = item.as_array() {
        return a.iter().map(|v| v.as_inline_table().cloned()).collect();
    }
    None
}

/// The standard table at `parent[key]`, made on demand (implicit, so it is
/// not written out empty). An inline table written by another tool (`uv`
/// leaves `tool.uv = {}` behind) is turned into a standard one first.
fn child_table<'a>(parent: &'a mut Table, key: &str) -> Result<&'a mut Table> {
    if let Some(inline) = parent.get(key).and_then(Item::as_inline_table).cloned() {
        // Re-inserted under a fresh key, so the inline form's spacing does
        // not end up in a header (`[tool.uv ]`); a parent left with nothing
        // but sub-tables needs no header of its own.
        let mut table = inline.into_table();
        table.set_implicit(true);
        parent.remove(key);
        parent.insert(key, Item::Table(table));
        if parent
            .iter()
            .all(|(_, v)| v.is_table_like() || v.is_array_of_tables())
        {
            parent.set_implicit(true);
        }
    }
    let mut implicit = Table::new();
    implicit.set_implicit(true);
    parent
        .entry(key)
        .or_insert(Item::Table(implicit))
        .as_table_mut()
        .with_context(|| format!("`{key}` in pyproject.toml is not a table"))
}

/// `child_table` at the document's top level.
fn top_table<'a>(doc: &'a mut DocumentMut, key: &str) -> Result<&'a mut Table> {
    if let Some(inline) = doc.get(key).and_then(Item::as_inline_table).cloned() {
        let mut table = inline.into_table();
        table.set_implicit(true);
        doc.remove(key);
        doc.insert(key, Item::Table(table));
    }
    let mut implicit = Table::new();
    implicit.set_implicit(true);
    doc.entry(key)
        .or_insert(Item::Table(implicit))
        .as_table_mut()
        .with_context(|| format!("`{key}` in pyproject.toml is not a table"))
}

/// A project rooted at the directory containing `pyproject.toml`. In a uv
/// workspace, `workspace` is the root project: that is where `.venv` lives.
pub struct Project {
    pub root: PathBuf,
    pub(crate) doc: DocumentMut,
    pub workspace: Option<Box<Project>>,
}

impl Project {
    /// Walks up from `start` looking for a `pyproject.toml`, the same way uv does,
    /// so policy applies no matter which subdirectory a command runs from.
    pub fn find(start: &Path) -> Result<Option<Project>> {
        let mut ancestors = start.ancestors();
        let Some(dir) = ancestors.find(|d| d.join(PYPROJECT).is_file()) else {
            return Ok(None);
        };
        let mut project = Self::load(dir)?;
        if !project.is_workspace_root() {
            for parent in ancestors {
                if parent.join(PYPROJECT).is_file() {
                    let candidate = Self::load(parent)?;
                    if candidate.is_workspace_root() && candidate.has_member(&project.root) {
                        project.workspace = Some(Box::new(candidate));
                    }
                    break;
                }
            }
        }
        Ok(Some(project))
    }

    /// `tool.uv.workspace.<key>` globs (`members`, `exclude`).
    fn member_patterns(&self, key: &str) -> Vec<String> {
        self.doc
            .get("tool")
            .and_then(|t| t.get("uv"))
            .and_then(|u| u.get("workspace"))
            .and_then(|w| w.get(key))
            .and_then(Item::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str())
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Whether `dir` matches the root's `members` globs and none of `exclude`.
    fn has_member(&self, dir: &Path) -> bool {
        let Ok(rel) = dir.strip_prefix(&self.root) else {
            return false;
        };
        let rel = rel.to_string_lossy().replace('\\', "/");
        self.member_patterns("members")
            .iter()
            .any(|p| glob_match(p, &rel))
            && !self
                .member_patterns("exclude")
                .iter()
                .any(|p| glob_match(p, &rel))
    }

    /// Packages `[tool.uv.sources]` binds to the workspace (`{ workspace = true }`).
    pub fn uv_workspace_sources(&self) -> Vec<String> {
        let Some(t) = self
            .doc
            .get("tool")
            .and_then(|t| t.get("uv"))
            .and_then(|u| u.get("sources"))
            .and_then(Item::as_table_like)
        else {
            return Vec::new();
        };
        t.iter()
            .filter(|(_, item)| {
                source_entries(item)
                    .unwrap_or_default()
                    .iter()
                    .any(|e| e.get("workspace").and_then(|w| w.as_bool()) == Some(true))
            })
            .map(|(pkg, _)| normalize(pkg))
            .collect()
    }

    fn is_workspace_root(&self) -> bool {
        self.doc
            .get("tool")
            .and_then(|t| t.get("uv"))
            .and_then(|u| u.get("workspace"))
            .is_some()
    }

    /// Where `.venv` lives: the workspace root, or the project itself.
    pub fn venv_root(&self) -> &Path {
        self.workspace.as_deref().map_or(&self.root, |w| &w.root)
    }

    /// Whether `[dependency-groups]` declares `group`.
    /// Whether `[project.optional-dependencies]` declares this extra.
    pub fn has_extra(&self, extra: &str) -> bool {
        self.requirement_sections()
            .1
            .contains_key(&normalize(extra))
    }

    pub fn has_group(&self, group: &str) -> bool {
        self.doc
            .get("dependency-groups")
            .and_then(Item::as_table_like)
            .is_some_and(|t| t.contains_key(group))
    }

    /// Whether `pyproject.toml` has PEP 621 `[project]` metadata (a poetry-only
    /// file does not).
    pub fn has_project_table(&self) -> bool {
        self.doc.get("project").is_some()
    }

    /// A poetry manifest with no PEP 621 metadata: uv can't sync it, vivar
    /// converts it on import.
    pub fn is_poetry_only(&self) -> bool {
        !self.has_project_table() && self.doc.get("tool").and_then(|t| t.get("poetry")).is_some()
    }

    /// `[project] requires-python`, if declared.
    pub fn requires_python(&self) -> Option<String> {
        self.doc
            .get("project")
            .and_then(|p| p.get("requires-python"))
            .and_then(Item::as_str)
            .map(str::to_owned)
    }

    /// `[project] version`, if declared.
    pub fn version(&self) -> Option<String> {
        self.doc
            .get("project")
            .and_then(|p| p.get("version"))
            .and_then(Item::as_str)
            .map(str::to_owned)
    }

    /// Requirements by section: `(dependencies, extras, groups)`.
    pub fn requirement_sections(&self) -> Sections {
        let strings = |item: Option<&Item>| -> Vec<String> {
            item.and_then(Item::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str())
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default()
        };
        let project = self.doc.get("project");
        let deps = strings(project.and_then(|p| p.get("dependencies")));
        let mut extras = std::collections::BTreeMap::new();
        if let Some(t) = project
            .and_then(|p| p.get("optional-dependencies"))
            .and_then(Item::as_table_like)
        {
            for (k, item) in t.iter() {
                extras.insert(normalize(k), strings(Some(item)));
            }
        }
        let mut groups = std::collections::BTreeMap::new();
        if let Some(t) = self
            .doc
            .get("dependency-groups")
            .and_then(Item::as_table_like)
        {
            // PEP 735: a group may include another; expand, guarding cycles.
            let raw: std::collections::BTreeMap<String, Vec<toml_edit::Value>> = t
                .iter()
                .filter_map(|(k, item)| {
                    item.as_array()
                        .map(|a| (k.to_owned(), a.iter().cloned().collect()))
                })
                .collect();
            fn expand(
                name: &str,
                raw: &std::collections::BTreeMap<String, Vec<toml_edit::Value>>,
                stack: &mut Vec<String>,
                out: &mut Vec<String>,
            ) {
                if stack.iter().any(|s| s == name) {
                    return;
                }
                stack.push(name.to_owned());
                for v in raw.get(name).into_iter().flatten() {
                    if let Some(s) = v.as_str() {
                        out.push(s.to_owned());
                    } else if let Some(inc) = v
                        .as_inline_table()
                        .and_then(|t| t.get("include-group"))
                        .and_then(|v| v.as_str())
                    {
                        expand(inc, raw, stack, out);
                    }
                }
                stack.pop();
            }
            for k in raw.keys() {
                let mut out = Vec::new();
                expand(k, &raw, &mut Vec::new(), &mut out);
                groups.insert(k.clone(), out);
            }
        }
        (deps, extras, groups)
    }

    /// Whether uv treats the project as an installable package (an editable
    /// root in the lock): `[build-system]` present or `tool.uv.package = true`,
    /// unless `tool.uv.package = false`.
    pub fn is_package(&self) -> bool {
        let uv = self.doc.get("tool").and_then(|t| t.get("uv"));
        match uv.and_then(|u| u.get("package")).and_then(Item::as_bool) {
            Some(b) => b,
            None => self.doc.get("build-system").is_some(),
        }
    }

    /// Project features the native resolver does not honour; it refuses
    /// rather than silently resolving something else.
    pub fn uv_only_features(&self) -> Vec<&'static str> {
        let mut v = Vec::new();
        let uv = self.doc.get("tool").and_then(|t| t.get("uv"));
        // Every table-shaped source is handled (index, workspace, git, url,
        // path, with group, extra and marker selectors); anything else is not.
        if let Some(t) = uv
            .and_then(|u| u.get("sources"))
            .and_then(Item::as_table_like)
        {
            for (_, item) in t.iter() {
                if source_entries(item).is_none() {
                    v.push("sources in a form other than a table (tool.uv.sources)");
                    break;
                }
            }
        }
        v
    }

    pub fn members(&self) -> Result<Vec<Project>> {
        if !self.is_workspace_root() {
            return Ok(Vec::new());
        }
        // Walk as deep as the member globs reach: a segment per level, and
        // without limit when one says `**`.
        let patterns = self.member_patterns("members");
        let max_depth = if patterns.iter().any(|p| p.contains("**")) {
            usize::MAX
        } else {
            patterns
                .iter()
                .map(|p| p.trim_matches('/').matches('/').count() + 1)
                .max()
                .unwrap_or(1)
        };
        let mut found = Vec::new();
        let mut stack = vec![(self.root.clone(), 1usize)];
        while let Some((dir, depth)) = stack.pop() {
            let Ok(entries) = fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if !path.is_dir() {
                    continue;
                }
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.starts_with('.')
                    || matches!(name.as_str(), "node_modules" | "target" | "dist" | "build")
                {
                    continue;
                }
                if path.join(PYPROJECT).is_file() && self.has_member(&path) {
                    found.push(path.clone());
                }
                if depth < max_depth {
                    stack.push((path, depth + 1));
                }
            }
        }
        found.sort();
        found.into_iter().map(|p| Self::load(&p)).collect()
    }

    /// `[[tool.uv.index]]` entries, in declaration order.
    pub fn uv_indexes(&self) -> Vec<UvIndex> {
        self.doc
            .get("tool")
            .and_then(|t| t.get("uv"))
            .and_then(|u| u.get("index"))
            .and_then(Item::as_array_of_tables)
            .map(|a| {
                a.iter()
                    .filter_map(|t| {
                        Some(UvIndex {
                            name: t.get("name").and_then(Item::as_str).map(str::to_owned),
                            url: t.get("url").and_then(Item::as_str)?.to_owned(),
                            explicit: t.get("explicit").and_then(Item::as_bool).unwrap_or(false),
                            default: t.get("default").and_then(Item::as_bool).unwrap_or(false),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// `[tool.uv.sources]`: normalized package → its entries, in order.
    pub fn uv_sources(&self) -> std::collections::BTreeMap<String, Vec<UvSource>> {
        let mut out = std::collections::BTreeMap::new();
        let Some(t) = self
            .doc
            .get("tool")
            .and_then(|t| t.get("uv"))
            .and_then(|u| u.get("sources"))
            .and_then(Item::as_table_like)
        else {
            return out;
        };
        for (pkg, item) in t.iter() {
            let mut entries = Vec::new();
            for e in source_entries(item).unwrap_or_default() {
                let text = |k: &str| e.get(k).and_then(|v| v.as_str()).map(str::to_owned);
                let kind = if let Some(i) = text("index") {
                    SourceKind::Index(i)
                } else if e.get("workspace").and_then(|w| w.as_bool()) == Some(true) {
                    SourceKind::Workspace
                } else if let Some(url) = text("git") {
                    SourceKind::Git {
                        url,
                        reference: text("rev")
                            .map(GitRef::Rev)
                            .or_else(|| text("tag").map(GitRef::Tag))
                            .or_else(|| text("branch").map(GitRef::Branch)),
                        subdirectory: text("subdirectory"),
                    }
                } else if let Some(url) = text("url") {
                    SourceKind::Url {
                        url,
                        subdirectory: text("subdirectory"),
                    }
                } else if let Some(path) = text("path") {
                    SourceKind::Path {
                        path,
                        editable: e.get("editable").and_then(|v| v.as_bool()),
                    }
                } else {
                    continue;
                };
                entries.push(UvSource {
                    kind,
                    group: text("group"),
                    extra: text("extra").map(|x| normalize(&x)),
                    marker: text("marker"),
                    base: self.root.clone(),
                });
            }
            if !entries.is_empty() {
                out.insert(normalize(pkg), entries);
            }
        }
        out
    }

    /// `[tool.uv.conflicts]`: sets of groups and extras that exclude each
    /// other (profiles). A member naming another package is left out.
    pub fn conflict_sets(&self) -> Vec<Vec<Selector>> {
        let own = normalize(&self.name());
        self.doc
            .get("tool")
            .and_then(|t| t.get("uv"))
            .and_then(|u| u.get("conflicts"))
            .and_then(Item::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|set| {
                        let items: Vec<Selector> = set
                            .as_array()?
                            .iter()
                            .filter_map(|m| {
                                let t = m.as_inline_table()?;
                                let package = t.get("package").and_then(|p| p.as_str());
                                if package.is_some_and(|p| normalize(p) != own) {
                                    return None;
                                }
                                if let Some(g) = t.get("group").and_then(|g| g.as_str()) {
                                    Some(Selector::Group(g.to_owned()))
                                } else {
                                    t.get("extra")
                                        .and_then(|e| e.as_str())
                                        .map(|e| Selector::Extra(normalize(e)))
                                }
                            })
                            .collect();
                        (!items.is_empty()).then_some(items)
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Two of `selected` (groups and extras) that a `[tool.uv.conflicts]` set
    /// says exclude each other, if any.
    pub fn conflicting(&self, selected: &[Selector]) -> Option<(Selector, Selector)> {
        for set in self.conflict_sets() {
            let chosen: Vec<&Selector> = set.iter().filter(|s| selected.contains(s)).collect();
            if chosen.len() > 1 {
                return Some((chosen[0].clone(), chosen[1].clone()));
            }
        }
        None
    }

    /// What a profile name selects: a dependency group, or an extra of the
    /// project when it is declared as one and not as a group.
    pub fn profile_selector(&self, profile: &str) -> Selector {
        if !self.has_group(profile) && self.has_extra(profile) {
            Selector::Extra(normalize(profile))
        } else {
            Selector::Group(profile.to_owned())
        }
    }

    /// `[tool.vivar] native-dependencies`: conda match specs by package
    /// name (`{ gdal = "*", cuda-toolkit = "12.*" }`), as written. A value
    /// that is no string gives a spec that does not parse, not a wildcard.
    pub fn native_dependencies(&self) -> Vec<String> {
        let table = self
            .doc
            .get("tool")
            .and_then(|t| t.get("vivar"))
            .and_then(|v| v.get("native-dependencies"))
            .and_then(Item::as_table_like);
        let Some(table) = table else {
            return Vec::new();
        };
        table
            .iter()
            .map(|(name, v)| {
                let Some(spec) = v.as_str().map(str::trim) else {
                    return format!("{} ={}", name.to_lowercase(), v.to_string().trim());
                };
                if spec.is_empty() || spec == "*" {
                    name.to_lowercase()
                } else {
                    format!("{} {spec}", name.to_lowercase())
                }
            })
            .collect()
    }

    /// `[tool.vivar] channels`, conda-forge when unset.
    pub fn channels(&self) -> Vec<String> {
        let list: Vec<String> = self
            .doc
            .get("tool")
            .and_then(|t| t.get("vivar"))
            .and_then(|v| v.get("channels"))
            .and_then(Item::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str())
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        if list.is_empty() {
            vec!["conda-forge".to_owned()]
        } else {
            list
        }
    }

    /// `[tool.vivar] native-python`: whether the native packages bring their
    /// own Python (the default). `false` locks them without one, for
    /// `pack --standalone` to lay over the standalone interpreter.
    pub fn native_python(&self) -> bool {
        self.doc
            .get("tool")
            .and_then(|t| t.get("vivar"))
            .and_then(|v| v.get("native-python"))
            .and_then(Item::as_bool)
            .unwrap_or(true)
    }

    /// `[tool.vivar] standalone-replaces`: packages whose files win over the
    /// same files of others in a `pack --standalone` folder, in this order.
    pub fn standalone_replaces(&self) -> Vec<String> {
        self.doc
            .get("tool")
            .and_then(|t| t.get("vivar"))
            .and_then(|v| v.get("standalone-replaces"))
            .and_then(Item::as_array)
            .map(|a| a.iter().filter_map(|v| v.as_str()).map(normalize).collect())
            .unwrap_or_default()
    }

    /// `[tool.vivar.standalone-env]`: variables the Python of a
    /// `pack --standalone` folder sets for itself and what it starts;
    /// `{root}` stands for the folder.
    pub fn standalone_env(&self) -> Result<Vec<(String, String)>> {
        let Some(table) = self
            .doc
            .get("tool")
            .and_then(|t| t.get("vivar"))
            .and_then(|v| v.get("standalone-env"))
        else {
            return Ok(Vec::new());
        };
        let table = table
            .as_table_like()
            .ok_or_else(|| anyhow!("[tool.vivar.standalone-env] must be a table"))?;
        table
            .iter()
            .map(|(name, v)| {
                let text = v.as_str().ok_or_else(|| {
                    anyhow!("{name} in [tool.vivar.standalone-env] must be a string")
                })?;
                if name.is_empty() || name.contains(['=', '\0']) || text.contains('\0') {
                    bail!("invalid variable {name:?} in [tool.vivar.standalone-env]");
                }
                Ok((name.to_owned(), text.to_owned()))
            })
            .collect()
    }

    /// `[tool.vivar] platforms` the native lock covers, this machine when unset.
    pub fn platforms(&self) -> Vec<String> {
        self.doc
            .get("tool")
            .and_then(|t| t.get("vivar"))
            .and_then(|v| v.get("platforms"))
            .and_then(Item::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str())
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default()
    }

    /// `[tool.vivar] profiles`: dependency groups that are machine variants.
    pub fn profiles(&self) -> Vec<String> {
        self.doc
            .get("tool")
            .and_then(|t| t.get("vivar"))
            .and_then(|v| v.get("profiles"))
            .and_then(Item::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str())
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default()
    }

    /// `[tool.vivar.scripts]`: named commands for `vivar run <name>`.
    pub fn script(&self, name: &str) -> Option<String> {
        self.doc
            .get("tool")
            .and_then(|t| t.get("vivar"))
            .and_then(|v| v.get("scripts"))
            .and_then(|s| s.get(name))
            .and_then(Item::as_str)
            .map(str::to_owned)
    }

    /// Like [`find`](Self::find), but a missing project is an error with a hint.
    pub fn require(start: &Path) -> Result<Project> {
        Self::find(start)?.with_context(|| {
            format!(
                "no {PYPROJECT} found in {} or any parent directory; run `vivar init` first",
                start.display()
            )
        })
    }

    pub fn load(root: &Path) -> Result<Project> {
        let path = root.join(PYPROJECT);
        let text =
            fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
        let doc = text
            .parse()
            .with_context(|| format!("parsing {}", path.display()))?;
        Ok(Project {
            root: root.to_path_buf(),
            doc,
            workspace: None,
        })
    }

    /// `[project] name`, falling back to the directory name.
    pub fn name(&self) -> String {
        self.doc
            .get("project")
            .and_then(|p| p.get("name"))
            .and_then(Item::as_str)
            .map(str::to_owned)
            .or_else(|| {
                self.root
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
            })
            .unwrap_or_else(|| "project".to_owned())
    }

    /// This project's policy, under the workspace root's and the org's.
    pub fn policy(&self) -> Result<Policy> {
        let mut policy = self.own_policy();
        if let Some(ws) = &self.workspace {
            policy = policy.merge(ws.own_policy());
        }
        // An org policy that exists but can't be read is an error, never skipped.
        if let Some((_, org)) = org_policy()? {
            policy = policy.merge(org);
        }
        Ok(policy)
    }

    fn own_policy(&self) -> Policy {
        let table = self
            .doc
            .get("tool")
            .and_then(|t| t.get("vivar"))
            .and_then(|v| v.get("policy"));
        Policy::from_table(table, &self.root)
    }

    /// A copy of the parsed manifest, for a project view rooted elsewhere.
    pub fn doc_clone(&self) -> DocumentMut {
        self.doc.clone()
    }

    /// Refuses requirements whose package name is on the deny list.
    pub fn check_requirements<S: AsRef<str>>(&self, reqs: &[S]) -> Result<()> {
        self.policy()?.check_deny(reqs)
    }

    /// Checks every dependency declared in `pyproject.toml` against the deny list,
    /// so hand-editing the file can't bypass `vivar add`.
    pub fn check_declared(&self) -> Result<()> {
        self.check_declared_without(&[])
    }

    /// `check_declared` for what a `remove` of `removed` leaves: the command
    /// that restores compliance must not be refused by what it removes.
    pub fn check_declared_without(&self, removed: &[String]) -> Result<()> {
        let gone = |r: &str| {
            removed
                .iter()
                .any(|x| normalize(x) == normalize(requirement_name(r)))
        };
        let mut reqs: Vec<String> = self
            .declared_requirements()
            .into_iter()
            .filter(|r| !gone(r))
            .collect();
        // Native dependencies answer to the same deny list.
        reqs.extend(
            self.native_dependencies()
                .iter()
                .map(|s| s.split_whitespace().next().unwrap_or(s).to_owned()),
        );
        // Build requirements are installed to build the project itself,
        // by either backend: the same deny list, no direct references
        // under a locked index.
        reqs.extend(self.build_requires());
        let policy = self.policy()?;
        policy
            .check_deny(&reqs)
            .map_err(|e| anyhow!("{e} (declared in {})", self.root.join(PYPROJECT).display()))?;
        // Sources and build requirements are declared per pyproject: the
        // root's, and each member's (a member required by the root is built
        // with its own).
        let each = |p: &Project| -> Result<()> {
            policy.check_sources(p, removed)?;
            policy
                .check_deny(&p.build_requires())
                .map_err(|e| anyhow!("{e} (build-system in {})", p.root.join(PYPROJECT).display()))
        };
        each(self)?;
        if let Some(ws) = &self.workspace {
            each(ws)?;
        }
        for member in self.workspace.as_deref().unwrap_or(self).members()? {
            each(&member)?;
        }
        Ok(())
    }

    /// `[build-system] requires`.
    pub fn build_requires(&self) -> Vec<String> {
        self.doc
            .get("build-system")
            .and_then(|b| b.get("requires"))
            .and_then(Item::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str())
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default()
    }

    /// All requirement strings from `[project] dependencies`,
    /// `[project.optional-dependencies]` and `[dependency-groups]`.
    pub fn declared_requirements(&self) -> Vec<String> {
        let mut out = Vec::new();
        let mut push_array = |item: Option<&Item>| {
            if let Some(arr) = item.and_then(Item::as_array) {
                out.extend(arr.iter().filter_map(|v| v.as_str()).map(str::to_owned));
            }
        };

        let project = self.doc.get("project");
        push_array(project.and_then(|p| p.get("dependencies")));
        let sections = [
            project.and_then(|p| p.get("optional-dependencies")),
            self.doc.get("dependency-groups"),
        ];
        for table in sections
            .into_iter()
            .flatten()
            .filter_map(Item::as_table_like)
        {
            for (_, item) in table.iter() {
                push_array(Some(item));
            }
        }
        out
    }
}

/// Adds an empty `[tool.vivar.policy]` deny list unless the project already
/// has a `[tool.vivar]` table. Settings for later phases are added when they
/// actually do something.
pub fn write_defaults(root: &Path) -> Result<()> {
    let path = root.join(PYPROJECT);
    let mut project = Project::load(root)?;

    let mut implicit = Table::new();
    implicit.set_implicit(true);
    let tool = project
        .doc
        .entry("tool")
        .or_insert(Item::Table(implicit))
        .as_table_mut()
        .context("`tool` in pyproject.toml is not a table")?;
    if tool.contains_key("vivar") {
        return Ok(());
    }

    let mut vivar = Table::new();
    vivar.set_implicit(true);
    let mut policy = Table::new();
    policy["deny"] = value(Array::new());
    vivar["policy"] = Item::Table(policy);
    tool["vivar"] = Item::Table(vivar);

    fs::write(&path, project.doc.to_string()).with_context(|| format!("writing {}", path.display()))
}

/// uv-style workspace globs: `*` and `?` within one path segment, `[...]`
/// classes (with `!` negation and ranges), `**` across segments. Matched by
/// character, so non-ASCII segments are fine.
pub fn glob_match(pattern: &str, path: &str) -> bool {
    fn segments(s: &str) -> Vec<&str> {
        s.split('/')
            .filter(|p| !p.is_empty() && *p != ".")
            .collect()
    }
    fn class_match(class: &[char], c: char) -> bool {
        let (negate, body) = match class.first() {
            Some('!') | Some('^') => (true, &class[1..]),
            _ => (false, class),
        };
        let mut i = 0;
        let mut hit = false;
        while i < body.len() {
            if i + 2 < body.len() && body[i + 1] == '-' {
                hit |= body[i] <= c && c <= body[i + 2];
                i += 3;
            } else {
                hit |= body[i] == c;
                i += 1;
            }
        }
        hit != negate
    }
    fn seg_match(p: &[char], s: &[char]) -> bool {
        match p.first() {
            None => s.is_empty(),
            Some('*') => (0..=s.len()).any(|i| seg_match(&p[1..], &s[i..])),
            Some('?') => !s.is_empty() && seg_match(&p[1..], &s[1..]),
            Some('[') => {
                let Some(close) = p.iter().position(|c| *c == ']') else {
                    return !s.is_empty() && s[0] == '[' && seg_match(&p[1..], &s[1..]);
                };
                !s.is_empty()
                    && class_match(&p[1..close], s[0])
                    && seg_match(&p[close + 1..], &s[1..])
            }
            Some(c) => !s.is_empty() && s[0] == *c && seg_match(&p[1..], &s[1..]),
        }
    }
    fn go(p: &[&str], s: &[&str]) -> bool {
        match (p.first(), s.first()) {
            (None, None) => true,
            (Some(&"**"), _) => go(&p[1..], s) || (!s.is_empty() && go(p, &s[1..])),
            (Some(pp), Some(ss)) => {
                let (pc, sc): (Vec<char>, Vec<char>) = (pp.chars().collect(), ss.chars().collect());
                seg_match(&pc, &sc) && go(&p[1..], &s[1..])
            }
            _ => false,
        }
    }
    go(&segments(pattern), &segments(path))
}

/// `"pandas[excel]>=2; python_version>'3.9'"` -> `"pandas"`
pub fn requirement_name(req: &str) -> &str {
    let end = req
        .find(|c: char| "<>=!~[;@ ".contains(c))
        .unwrap_or(req.len());
    &req[..end]
}

/// PEP 503 name normalization (simplified): case-insensitive, `_`/`.` == `-`.
pub fn normalize(name: &str) -> String {
    name.trim().to_lowercase().replace(['_', '.'], "-")
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("vivar-unit-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            TempDir(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn project_with(dir: &Path, pyproject: &str) -> Project {
        fs::write(dir.join(PYPROJECT), pyproject).unwrap();
        Project::load(dir).unwrap()
    }

    #[test]
    fn system_policy_is_read_under_the_users_and_locks_what_it_says() {
        let tmp = TempDir::new("locked-policy");
        let user = tmp.0.join("user.toml");
        let system = tmp.0.join("system.toml");
        fs::write(
            &user,
            "[policy]\ndeny = [\"left-pad\"]\nindex-url = \"https://user.example/simple\"\ntrusted-keys = [\"aa\"]\n",
        )
        .unwrap();
        // No system file: the user's file alone.
        let (path, policy) = org_policy_from(std::slice::from_ref(&user), &system)
            .unwrap()
            .unwrap();
        assert_eq!(path, user);
        assert!(!policy.locked);
        assert_eq!(policy.trusted_keys, ["aa"]);
        // An unlocked system file adds its restrictions; the user's index stays.
        fs::write(
            &system,
            "[policy]\ndeny = [\"requests\"]\nindex-url = \"https://mirror.example/simple\"\ntrusted-keys = [\"bb\"]\n",
        )
        .unwrap();
        let (path, policy) = org_policy_from(std::slice::from_ref(&user), &system)
            .unwrap()
            .unwrap();
        assert_eq!(path, user);
        assert_eq!(policy.deny, ["left-pad", "requests"]);
        assert_eq!(
            policy.index_url.as_deref(),
            Some("https://user.example/simple")
        );
        assert_eq!(policy.trusted_keys, ["aa", "bb"]);
        // Locked: the system's index and keys are the only ones, even for a
        // project policy merged under it.
        fs::write(
            &system,
            "[policy]\nlocked = true\ndeny = [\"requests\"]\nindex-url = \"https://mirror.example/simple\"\nconda-url = \"https://mirror.example/conda\"\ntrusted-keys = [\"bb\"]\n",
        )
        .unwrap();
        let (_, org) = org_policy_from(std::slice::from_ref(&user), &system)
            .unwrap()
            .unwrap();
        assert!(org.locked);
        assert_eq!(
            org.index_url.as_deref(),
            Some("https://mirror.example/simple")
        );
        assert_eq!(org.trusted_keys, ["bb"]);
        let project = Policy {
            index_url: Some("./wheelhouse".into()),
            conda_url: Some("https://proj.example".into()),
            trusted_keys: vec!["cc".into()],
            deny: vec!["six".into()],
            ..Policy::default()
        }
        .merge(org);
        assert!(project.locked);
        assert_eq!(
            project.index_url.as_deref(),
            Some("https://mirror.example/simple")
        );
        assert_eq!(
            project.conda_url.as_deref(),
            Some("https://mirror.example/conda")
        );
        assert_eq!(project.trusted_keys, ["bb"]);
        assert_eq!(project.deny, ["six", "left-pad", "requests"]);
        // Declared sources answer to the locked index: another index, git
        // or a URL is refused; a path is local and fine.
        let locked_index = Policy {
            locked: true,
            index_url: Some("https://mirror.example/simple/".into()),
            conda_url: Some("https://mirror.example/conda".into()),
            ..Policy::default()
        };
        let proj = tmp.0.join("proj");
        fs::create_dir_all(&proj).unwrap();
        let base = "[project]\nname = \"p\"\nversion = \"0\"\ndependencies = [\"six\"]\n";
        let project = project_with(&proj, base);
        locked_index.check_sources(&project, &[]).unwrap();
        let project = project_with(
            &proj,
            &format!("{base}[[tool.uv.index]]\nname = \"m\"\nurl = \"https://mirror.example/simple\"\n[tool.uv.sources]\nsix = {{ index = \"m\" }}\nlocal = {{ path = \"./local\" }}\n"),
        );
        locked_index.check_sources(&project, &[]).unwrap();
        for bad in [
            "[[tool.uv.index]]\nurl = \"https://pypi.org/simple\"\n",
            "[tool.uv.sources]\nsix = { git = \"https://github.com/benjaminp/six\" }\n",
            "[tool.uv.sources]\nsix = { url = \"https://files.example/six.whl\" }\n",
        ] {
            let project = project_with(&proj, &format!("{base}{bad}"));
            let err = locked_index
                .check_sources(&project, &[])
                .unwrap_err()
                .to_string();
            assert!(err.contains("locked policy index"), "{err}");
        }
        assert!(Policy::default().check_sources(&project, &[]).is_ok());
        // Channel URLs must live under the locked conda mirror.
        locked_index.check_channel("conda-forge").unwrap();
        locked_index
            .check_channel("https://mirror.example/conda/conda-forge")
            .unwrap();
        let err = locked_index
            .check_channel("https://conda.anaconda.org/conda-forge")
            .unwrap_err()
            .to_string();
        assert!(err.contains("locked conda mirror"), "{err}");
        for sneaky in [
            "https://mirror.example/conda/../unapproved",
            "../unapproved",
            "https://mirror.example/conda/./x",
            "conda-forge?x=1",
            "conda%2dforge",
        ] {
            let err = locked_index.check_channel(sneaky).unwrap_err().to_string();
            assert!(err.contains("not a plain channel"), "{sneaky}: {err}");
        }
        // Escapes in a mirror's credentials are not escapes in its path.
        let private = Policy {
            locked: true,
            conda_url: Some("https://user:p%40ss@mirror.example/conda".into()),
            ..Policy::default()
        };
        private.check_channel("conda-forge").unwrap();
        private
            .check_channel("https://user:p%40ss@mirror.example/conda/conda-forge")
            .unwrap();
        private
            .check_package_url(
                "https://user:p%40ss@mirror.example/conda/conda-forge/noarch/six.conda",
            )
            .unwrap();
        // The lock answers to the locked index: a registry elsewhere, git or a
        // URL is refused; local paths and the project itself are fine.
        let lock_text = |source: &str| {
            format!(
                "version = 1\n[[package]]\nname = \"p\"\nversion = \"0\"\nsource = {{ virtual = \".\" }}\n[[package]]\nname = \"six\"\nversion = \"1.17.0\"\nsource = {{ {source} }}\n"
            )
        };
        let lock = |source: &str| crate::lock::Lock::parse(&lock_text(source)).unwrap();
        locked_index
            .check_lock(None, &lock("registry = \"https://mirror.example/simple\""))
            .unwrap();
        locked_index
            .check_lock(None, &lock("directory = \"../six\""))
            .unwrap();
        for bad in [
            "registry = \"https://pypi.org/simple\"",
            "git = \"https://github.com/benjaminp/six?rev=abc#abc\"",
            "url = \"https://files.example/six.whl\"",
        ] {
            let err = locked_index
                .check_lock(None, &lock(bad))
                .unwrap_err()
                .to_string();
            assert!(err.contains("locked index policy violated"), "{bad}: {err}");
        }
        Policy::default()
            .check_lock(None, &lock("registry = \"https://pypi.org/simple\""))
            .unwrap();
        // The registry label is not enough: the artifacts must come from it.
        let text = format!(
            "{}wheels = [{{ url = \"https://files.example/six.whl\", hash = \"sha256:{}\" }}]\n",
            lock_text("registry = \"https://mirror.example/simple\""),
            "0".repeat(64)
        );
        let err = locked_index
            .check_lock(None, &crate::lock::Lock::parse(&text).unwrap())
            .unwrap_err()
            .to_string();
        assert!(err.contains("artifact outside"), "{err}");
        let text = format!(
            "{}wheels = [{{ url = \"https://mirror.example/files/six.whl\", hash = \"sha256:{}\" }}]\n",
            lock_text("registry = \"https://mirror.example/simple\""),
            "0".repeat(64)
        );
        locked_index
            .check_lock(None, &crate::lock::Lock::parse(&text).unwrap())
            .unwrap();
        // PyPI hands files out from files.pythonhosted.org; a mirror's CDN
        // is named in `artifact-hosts`.
        let pypi = Policy {
            locked: true,
            index_url: Some("https://pypi.org/simple".into()),
            ..Policy::default()
        };
        let text = format!(
            "{}wheels = [{{ url = \"https://files.pythonhosted.org/p/six.whl\", hash = \"sha256:{}\" }}]\n",
            lock_text("registry = \"https://pypi.org/simple\""),
            "0".repeat(64)
        );
        pypi.check_lock(None, &crate::lock::Lock::parse(&text).unwrap())
            .unwrap();
        let text = format!(
            "{}wheels = [{{ url = \"https://cdn.example/six.whl\", hash = \"sha256:{}\" }}]\n",
            lock_text("registry = \"https://mirror.example/simple\""),
            "0".repeat(64)
        );
        assert!(locked_index
            .check_lock(None, &crate::lock::Lock::parse(&text).unwrap())
            .is_err());
        let with_cdn = Policy {
            artifact_hosts: vec!["cdn.example".into()],
            ..locked_index.clone()
        };
        with_cdn
            .check_lock(None, &crate::lock::Lock::parse(&text).unwrap())
            .unwrap();
        // A file:// index is a wheelhouse: the lock records its path, which
        // is no foreign registry.
        let wheelhouse = Policy {
            locked: true,
            index_url: Some("file:///srv/wheels".into()),
            ..Policy::default()
        };
        wheelhouse
            .check_lock(None, &lock("registry = \"/srv/wheels\""))
            .unwrap();
        assert!(wheelhouse
            .check_lock(None, &lock("url = \"https://files.example/six.whl\""))
            .is_err());
        // A lock's package URLs answer to the mirror too.
        locked_index
            .check_package_url("https://mirror.example/conda/conda-forge/noarch/six-1.17.0.conda")
            .unwrap();
        for bad in [
            "https://conda.anaconda.org/conda-forge/noarch/six-1.17.0.conda",
            "https://mirror.example/conda/../x/six.conda",
        ] {
            assert!(locked_index.check_package_url(bad).is_err(), "{bad}");
        }
        Policy::default()
            .check_package_url("https://conda.anaconda.org/conda-forge/noarch/six-1.17.0.conda")
            .unwrap();
        // Unlocked, a CDN's signed URL is fine.
        Policy::default()
            .check_package_url("https://cdn.example/six.conda?sig=abc&exp=1")
            .unwrap();
        assert!(locked_index.allows_download("https://mirror.example/files/a.whl"));
        assert!(!locked_index.allows_download("https://files.example/a.whl"));
        assert!(Policy::default().allows_download("https://files.example/a.whl"));
        assert!(!wheelhouse.allows_download("https://mirror.example/files/a.whl"));
        // Direct references name their own source, so a locked index refuses them.
        locked_index.check_deny(&["six>=1", "numpy"]).unwrap();
        let err = locked_index
            .check_deny(&["six @ https://files.example/six.whl"])
            .unwrap_err()
            .to_string();
        assert!(err.contains("direct reference"), "{err}");
        Policy::default()
            .check_deny(&["six @ https://files.example/six.whl"])
            .unwrap();
        // A missing user file (VIVAR_POLICY pointing nowhere) still yields the system's.
        let (path, _) = org_policy_from(&[tmp.0.join("missing.toml")], &system)
            .unwrap()
            .unwrap();
        assert_eq!(path, system);
    }

    #[cfg(unix)]
    #[test]
    fn a_system_policy_must_be_root_owned_and_not_writable_by_others() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let tmp = TempDir::new("syspolicy");
        let file = tmp.0.join("policy.toml");
        fs::write(&file, "[policy]\nlocked = true\n").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
        fs::set_permissions(&tmp.0, fs::Permissions::from_mode(0o755)).unwrap();
        let problem = system_policy_problem(&file);
        // The file is ours: root-owned only when the tests run as root (and
        // then a world-writable temp directory above it is itself a finding).
        if fs::metadata(&file).unwrap().uid() == 0 {
            fs::set_permissions(&file, fs::Permissions::from_mode(0o666)).unwrap();
            let problem = system_policy_problem(&file).unwrap();
            assert!(problem.contains("writable"), "{problem}");
        } else {
            let problem = problem.unwrap();
            assert!(problem.contains("not root"), "{problem}");
            // A symlink is judged by its owner, so a user's link to a good
            // file is a finding too.
            let link = tmp.0.join("link.toml");
            std::os::unix::fs::symlink(&file, &link).unwrap();
            let problem = system_policy_problem(&link).unwrap();
            assert!(problem.contains("not root"), "{problem}");
        }
    }

    #[test]
    fn parses_requirement_names() {
        assert_eq!(requirement_name("numpy"), "numpy");
        assert_eq!(requirement_name("pandas>=2"), "pandas");
        assert_eq!(requirement_name("requests[socks]~=2.31"), "requests");
        assert_eq!(requirement_name("foo; python_version>'3.9'"), "foo");
        assert_eq!(requirement_name("pkg @ https://x/pkg.whl"), "pkg");
    }

    #[test]
    fn normalizes_names() {
        assert_eq!(normalize("Zope.Interface"), "zope-interface");
        assert_eq!(normalize("typing_extensions"), "typing-extensions");
    }

    #[test]
    fn deny_list_blocks_packages() {
        let tmp = TempDir::new("deny");
        let project = project_with(
            &tmp.0,
            "[project]\nname = \"t\"\n\n[tool.vivar.policy]\ndeny = [\"Bad_Pkg\"]\n",
        );
        assert!(project.check_requirements(&["numpy"]).is_ok());
        assert!(project.check_requirements(&["bad-pkg>=1"]).is_err());
    }

    #[test]
    fn reads_policy_with_defaults() {
        let tmp = TempDir::new("policy");
        let project = project_with(&tmp.0, "[project]\nname = \"t\"\n");
        assert_eq!(project.policy().unwrap(), Policy::default());

        let project = project_with(
            &tmp.0,
            "[tool.vivar.policy]\ndeny = [\"a\"]\nindex-url = \"https://pypi.internal/simple\"\n",
        );
        assert_eq!(
            project.policy().unwrap(),
            Policy {
                deny: vec!["a".into()],
                index_url: Some("https://pypi.internal/simple".into()),
                ..Default::default()
            }
        );
    }

    #[test]
    fn collects_declared_requirements_from_all_sections() {
        let tmp = TempDir::new("declared");
        let project = project_with(
            &tmp.0,
            r#"
[project]
name = "t"
dependencies = ["numpy", "pandas>=2"]

[project.optional-dependencies]
excel = ["openpyxl"]

[dependency-groups]
dev = ["pytest", { include-group = "lint" }]
lint = ["ruff"]
"#,
        );
        let mut reqs = project.declared_requirements();
        reqs.sort();
        assert_eq!(reqs, ["numpy", "openpyxl", "pandas>=2", "pytest", "ruff"]);
    }

    #[test]
    fn declared_check_catches_hand_edits() {
        let tmp = TempDir::new("handedit");
        let project = project_with(
            &tmp.0,
            "[project]\nname = \"t\"\ndependencies = [\"Requests\"]\n\n[tool.vivar.policy]\ndeny = [\"requests\"]\n",
        );
        let err = project.check_declared().unwrap_err().to_string();
        assert!(err.contains("Requests"), "{err}");
    }

    #[test]
    fn finds_project_from_subdirectory() {
        let tmp = TempDir::new("find");
        fs::write(tmp.0.join(PYPROJECT), "[project]\nname = \"t\"\n").unwrap();
        let sub = tmp.0.join("src").join("pkg");
        fs::create_dir_all(&sub).unwrap();

        let found = Project::find(&sub)
            .unwrap()
            .expect("project should be found");
        assert_eq!(found.root, tmp.0);
        assert!(Project::find(&std::env::temp_dir()).unwrap().is_none());
    }

    #[test]
    fn write_defaults_is_idempotent_and_preserves_existing() {
        let tmp = TempDir::new("defaults");
        fs::write(tmp.0.join(PYPROJECT), "[project]\nname = \"t\"\n").unwrap();
        write_defaults(&tmp.0).unwrap();
        let first = fs::read_to_string(tmp.0.join(PYPROJECT)).unwrap();
        assert!(first.contains("[tool.vivar.policy]\ndeny = []"), "{first}");

        write_defaults(&tmp.0).unwrap();
        assert_eq!(fs::read_to_string(tmp.0.join(PYPROJECT)).unwrap(), first);

        let custom = "[project]\nname = \"t\"\n\n[tool.vivar.policy]\ndeny = [\"x\"]\n";
        fs::write(tmp.0.join(PYPROJECT), custom).unwrap();
        write_defaults(&tmp.0).unwrap();
        assert_eq!(fs::read_to_string(tmp.0.join(PYPROJECT)).unwrap(), custom);
    }

    #[test]
    fn org_policy_merges_on_top() {
        let project = Policy {
            deny: vec!["a".into()],
            index_url: Some("/wheelhouse".into()),
            allow_licenses: Some(vec!["MIT".into(), "GPL-3.0-only".into()]),
            ..Default::default()
        };
        let org = Policy {
            deny: vec!["b".into(), "a".into()],
            index_url: Some("https://mirror/simple".into()),
            allow_licenses: Some(vec!["mit".into(), "Apache-2.0".into()]),
            license_exceptions: vec!["legacy".into()],
            require_hashes: true,
            ..Default::default()
        };
        let merged = project.merge(org);
        assert_eq!(merged.deny, vec!["a", "b"]);
        assert_eq!(merged.index_url.as_deref(), Some("/wheelhouse"));
        assert_eq!(merged.allow_licenses, Some(vec!["MIT".to_owned()]));
        assert_eq!(merged.license_exceptions, vec!["legacy"]);
        assert!(merged.require_hashes);

        let only_org = Policy::default().merge(Policy {
            allow_licenses: Some(vec!["MIT".into()]),
            ..Default::default()
        });
        assert_eq!(only_org.allow_licenses, Some(vec!["MIT".to_owned()]));

        // Nothing in common: nothing is allowed, rather than everything.
        let disjoint = Policy {
            allow_licenses: Some(vec!["GPL-3.0-only".into()]),
            ..Default::default()
        }
        .merge(Policy {
            allow_licenses: Some(vec!["MIT".into()]),
            ..Default::default()
        });
        assert_eq!(disjoint.allow_licenses, Some(Vec::new()));
    }

    #[test]
    fn declares_profiles_with_conflicts() {
        let tmp = TempDir::new("profiles");
        fs::write(
            tmp.0.join(PYPROJECT),
            "[project]\nname = \"t\"\ndependencies = []\n",
        )
        .unwrap();
        declare_profile(&tmp.0, "cpu", &["torch".into()]).unwrap();
        declare_profile(&tmp.0, "cu124", &["torch".into(), "torchvision".into()]).unwrap();
        declare_profile(&tmp.0, "cu124", &["torch".into()]).unwrap();
        let project = Project::load(&tmp.0).unwrap();
        assert_eq!(project.profiles(), vec!["cpu", "cu124"]);
        let text = fs::read_to_string(tmp.0.join(PYPROJECT)).unwrap();
        assert!(text.contains("download.pytorch.org/whl/cpu"), "{text}");
        assert!(text.contains("download.pytorch.org/whl/cu124"), "{text}");
        assert!(text.contains("conflicts"), "{text}");
        // An unrelated conflict set survives profile changes.
        let with_extra = text.replace(
            "conflicts = [",
            "conflicts = [[{ extra = \"a\" }, { extra = \"b\" }], ",
        );
        fs::write(tmp.0.join(PYPROJECT), with_extra).unwrap();
        declare_profile(&tmp.0, "cu128", &["torch".into()]).unwrap();
        let text = fs::read_to_string(tmp.0.join(PYPROJECT)).unwrap();
        assert!(text.contains("{ extra = \"a\" }"), "{text}");
        assert_eq!(text.matches("group = \"cu128\"").count(), 2, "{text}");
        assert!(
            text.contains("{ index = \"pytorch-cpu\", group = \"cpu\" }"),
            "{text}"
        );
        assert_eq!(
            text.matches("index = \"pytorch-cu124\", group = \"cu124\"")
                .count(),
            2,
            "{text}"
        );
        assert_eq!(pytorch_variant_tag("12.4"), "cu124");
        assert_eq!(pytorch_variant_tag("cu118"), "cu118");
        assert_eq!(pytorch_variant_tag("CPU"), "cpu");
        assert_eq!(pytorch_variant_tag("rocm6.2"), "rocm6.2");
    }

    #[test]
    fn reads_typed_sources_and_conflicts() {
        let tmp = TempDir::new("sources");
        let project = project_with(
            &tmp.0,
            "[project]\nname = \"t\"\ndependencies = []\n[project.optional-dependencies]\ncpu = []\ngpu = []\n\n[tool.uv.sources]\na = { index = \"x\", group = \"g\" }\nb = [{ git = \"https://h/r.git\", tag = \"v1\", subdirectory = \"sub\", marker = \"sys_platform == 'linux'\" }, { url = \"https://h/b.whl\" }]\nc = { path = \"../c\", editable = true }\nd = { workspace = true }\ne = { index = \"x\", extra = \"GPU\" }\n\n[tool.uv]\nconflicts = [[{ extra = \"cpu\" }, { extra = \"gpu\" }], [{ group = \"a\" }, { package = \"other\", group = \"b\" }]]\n",
        );
        let sources = project.uv_sources();
        assert_eq!(sources["a"][0].kind, SourceKind::Index("x".into()));
        assert_eq!(
            sources["a"][0].selector(),
            Some(Selector::Group("g".into()))
        );
        assert_eq!(
            sources["b"][0].kind,
            SourceKind::Git {
                url: "https://h/r.git".into(),
                reference: Some(GitRef::Tag("v1".into())),
                subdirectory: Some("sub".into()),
            }
        );
        assert_eq!(
            sources["b"][0].marker.as_deref(),
            Some("sys_platform == 'linux'")
        );
        assert_eq!(
            sources["b"][1].kind,
            SourceKind::Url {
                url: "https://h/b.whl".into(),
                subdirectory: None
            }
        );
        assert_eq!(
            sources["c"][0].kind,
            SourceKind::Path {
                path: "../c".into(),
                editable: Some(true)
            }
        );
        assert_eq!(sources["c"][0].base, tmp.0);
        assert_eq!(sources["d"][0].kind, SourceKind::Workspace);
        assert_eq!(
            sources["e"][0].selector(),
            Some(Selector::Extra("gpu".into()))
        );
        assert_eq!(
            project.conflict_sets(),
            vec![
                vec![Selector::Extra("cpu".into()), Selector::Extra("gpu".into())],
                vec![Selector::Group("a".into())],
            ]
        );
        assert!(project.uv_only_features().is_empty());

        // `uv remove` leaves `tool.uv = {}` behind: still a table to us.
        let text = fs::read_to_string(tmp.0.join(PYPROJECT)).unwrap();
        let cut = text.find("[tool.uv.sources]").unwrap();
        fs::write(
            tmp.0.join(PYPROJECT),
            format!("{}[tool]\nuv = {{}}\n", &text[..cut]),
        )
        .unwrap();
        add_path_source(&tmp.0, "Mini_Pkg", "wheels/mini.whl", false).unwrap();
        add_path_source(&tmp.0, "lib", "../lib", true).unwrap();
        let text = fs::read_to_string(tmp.0.join(PYPROJECT)).unwrap();
        assert!(
            text.contains("mini-pkg = { path = \"wheels/mini.whl\" }"),
            "{text}"
        );
        assert!(
            text.contains("lib = { path = \"../lib\", editable = true }"),
            "{text}"
        );
        assert!(
            text.contains("\n[tool.uv.sources]\n")
                && !text.contains("[tool]\n")
                && !text.contains("[tool.uv ]"),
            "{text}"
        );
        remove_source(&tmp.0, "mini-pkg").unwrap();
        let text = fs::read_to_string(tmp.0.join(PYPROJECT)).unwrap();
        assert!(!text.contains("mini-pkg"), "{text}");
        // Removing from a project without sources changes nothing.
        let before =
            "[project]\nname = \"t\"\ndependencies = []\n\n[tool.vivar.policy]\ndeny = []\n";
        fs::write(tmp.0.join(PYPROJECT), before).unwrap();
        remove_source(&tmp.0, "nothing").unwrap();
        assert_eq!(fs::read_to_string(tmp.0.join(PYPROJECT)).unwrap(), before);
        assert_eq!(
            relative_path(Path::new("/a/b"), Path::new("/a/b/c/d.whl")),
            "c/d.whl"
        );
        assert_eq!(relative_path(Path::new("/a/b"), Path::new("/a/x")), "../x");
        assert_eq!(relative_path(Path::new("/a/b"), Path::new("/a/b")), ".");
        #[cfg(unix)]
        {
            // One tree spelled two ways through a symlink is still one tree.
            let real = tmp.0.join("real");
            fs::create_dir_all(real.join("wheels")).unwrap();
            fs::write(real.join("wheels").join("x.whl"), b"").unwrap();
            let link = tmp.0.join("link");
            std::os::unix::fs::symlink(&real, &link).unwrap();
            assert_eq!(
                relative_path(&real, &link.join("wheels").join("x.whl")),
                "wheels/x.whl"
            );
        }
    }

    #[test]
    fn native_dependencies_and_channel_policy() {
        let tmp = TempDir::new("nativedeps");
        fs::write(
            tmp.0.join(PYPROJECT),
            "[project]\nname = \"t\"\ndependencies = []\n\n[tool.vivar.policy]\ndeny = []\nblocked-channels = [\"bioconda\"]\n",
        )
        .unwrap();
        add_native(
            &tmp.0,
            &[
                "GDAL".into(),
                "cuda-toolkit 12.*".into(),
                "numpy=1.26".into(),
            ],
        )
        .unwrap();
        let text = fs::read_to_string(tmp.0.join(PYPROJECT)).unwrap();
        assert!(text.contains("[tool.vivar.native-dependencies]"), "{text}");
        assert!(
            text.contains("gdal = \"*\"")
                && text.contains("cuda-toolkit = \"12.*\"")
                && text.contains("numpy = \"1.26\""),
            "{text}"
        );
        let project = Project::load(&tmp.0).unwrap();
        assert_eq!(
            project.native_dependencies(),
            vec!["gdal", "cuda-toolkit 12.*", "numpy 1.26"]
        );
        assert_eq!(project.channels(), vec!["conda-forge"]);
        assert!(project.platforms().is_empty());
        assert!(add_native(&tmp.0, &["a b c d".into()]).is_err());
        assert!(add_native(&tmp.0, &["__glibc".into()]).is_err());
        let missing = remove_native(&tmp.0, &["gdal".into(), "nothing".into()]).unwrap();
        assert_eq!(missing, vec!["nothing"]);
        assert!(!Project::load(&tmp.0)
            .unwrap()
            .native_dependencies()
            .iter()
            .any(|d| d == "gdal"));

        let policy = project.policy().unwrap();
        assert!(policy.check_channel("conda-forge").is_ok());
        assert!(policy
            .check_channel("https://prefix.dev/conda-forge")
            .is_ok());
        assert!(policy.check_channel("defaults").is_err());
        assert!(policy
            .check_channel("https://repo.anaconda.com/pkgs/main")
            .is_err());
        assert!(policy.check_channel("bioconda").is_err());
        assert_eq!(
            policy.channel_url("conda-forge"),
            "https://conda.anaconda.org/conda-forge"
        );
        let mut mirrored = policy.clone();
        mirrored.conda_url = Some("https://artifactory.example/conda".into());
        mirrored.allow_anaconda_defaults = Some(true);
        assert_eq!(
            mirrored.channel_url("conda-forge"),
            "https://artifactory.example/conda/conda-forge"
        );
        assert!(mirrored.check_channel("defaults").is_ok());
        assert_eq!(mirrored.channel_url("https://x/y/"), "https://x/y");
    }

    #[test]
    fn runtime_env_follows_policy() {
        let tmp = TempDir::new("runtime");
        let project = project_with(
            &tmp.0,
            "[project]\nname = \"t\"\n[tool.vivar.policy]\ntelemetry = \"off\"\nnetwork = \"offline\"\nrequire-wheels = true\n",
        );
        let policy = project.own_policy();
        assert!(policy.require_wheels && policy.telemetry_off && policy.offline);
        let env = policy.runtime_env();
        assert!(env.contains(&("HF_HUB_OFFLINE", "1")) && env.contains(&("DO_NOT_TRACK", "1")));
        assert!(Policy::default().runtime_env().is_empty());
    }

    #[test]
    fn routes_packages_to_a_cuda_index() {
        let tmp = TempDir::new("cuda");
        fs::write(
            tmp.0.join(PYPROJECT),
            "[project]\nname = \"t\"\ndependencies = []\n",
        )
        .unwrap();
        route_to_pytorch_index(
            &tmp.0,
            &["torch>=2".into(), "torchvision".into()],
            "12.4",
            None,
        )
        .unwrap();
        route_to_pytorch_index(&tmp.0, &["torchaudio".into()], "12.4", None).unwrap();
        let text = fs::read_to_string(tmp.0.join(PYPROJECT)).unwrap();
        assert_eq!(
            text.matches("download.pytorch.org/whl/cu124").count(),
            1,
            "{text}"
        );
        assert!(text.contains("explicit = true"), "{text}");
        for pkg in ["torch", "torchvision", "torchaudio"] {
            assert!(
                text.contains(&format!("{pkg} = {{ index = \"pytorch-cu124\" }}")),
                "{text}"
            );
        }
    }

    #[test]
    fn lib_layout_nests_dotted_names() {
        let tmp = TempDir::new("lib");
        init_files(&tmp.0, "acme.widgets", [3, 12, 0], Template::Library).unwrap();
        assert!(tmp.0.join("src/acme/__init__.py").is_file());
        assert!(tmp.0.join("src/acme/widgets/__init__.py").is_file());
        let text = fs::read_to_string(tmp.0.join(PYPROJECT)).unwrap();
        assert!(text.contains("[tool.hatch.build.targets.wheel]"), "{text}");
        assert!(text.contains("packages = [\"src/acme\"]"), "{text}");
        // write_defaults must still have added the vivar policy table.
        assert!(text.contains("[tool.vivar.policy]"), "{text}");
    }

    #[test]
    fn edits_dependencies_in_place() {
        let tmp = TempDir::new("deps");
        fs::write(
            tmp.0.join(PYPROJECT),
            "[project]\nname = \"t\"\nversion = \"0.1.0\"\ndependencies = [\n    \"six>=1\",\n]\n",
        )
        .unwrap();
        add_dependency(&tmp.0, "requests>=2", None).unwrap();
        add_dependency(&tmp.0, "six>=1.16", None).unwrap();
        add_dependency(&tmp.0, "pytest", Some("dev")).unwrap();
        let project = Project::load(&tmp.0).unwrap();
        let (deps, _, groups) = project.requirement_sections();
        assert_eq!(deps, vec!["requests>=2", "six>=1.16"]);
        assert_eq!(groups["dev"], vec!["pytest"]);
        assert!(remove_dependency(&tmp.0, "Six").unwrap());
        assert!(!remove_dependency(&tmp.0, "nothing").unwrap());
        let project = Project::load(&tmp.0).unwrap();
        assert_eq!(project.requirement_sections().0, vec!["requests>=2"]);
        assert_eq!(project.version().as_deref(), Some("0.1.0"));
    }

    #[test]
    fn pins_python_series() {
        let tmp = TempDir::new("pin");
        fs::write(
            tmp.0.join(PYPROJECT),
            "[project]\nname = \"t\"\nrequires-python = \">=3.10, <3.14\"\n",
        )
        .unwrap();
        pin_python(&tmp.0, &tmp.0, [3, 13, 2]).unwrap();
        assert_eq!(
            fs::read_to_string(tmp.0.join(".python-version")).unwrap(),
            "3.13\n"
        );
        assert!(fs::read_to_string(tmp.0.join(PYPROJECT))
            .unwrap()
            .contains("requires-python = \">=3.13, <3.14\""));
    }

    #[test]
    fn workspace_globs() {
        assert!(glob_match("pkgs/*", "pkgs/a"));
        assert!(!glob_match("pkgs/*", "pkgs/a/b"));
        assert!(glob_match("pkgs/**", "pkgs/a/b"));
        assert!(glob_match("pkgs/lib-*", "pkgs/lib-x"));
        assert!(!glob_match("pkgs/lib-*", "pkgs/x"));
        assert!(glob_match("exact/path", "exact/path"));
        assert!(!glob_match("other/*", "pkgs/a"));
        assert!(glob_match("*", "a"));
        assert!(glob_match("pkgs/[ab]", "pkgs/a"));
        assert!(!glob_match("pkgs/[ab]", "pkgs/c"));
        assert!(glob_match("pkgs/[!ab]", "pkgs/c"));
        assert!(glob_match("pkgs/lib-[0-9]", "pkgs/lib-7"));
        assert!(glob_match("pkgs/a?", "pkgs/ab"));
        assert!(!glob_match("pkgs/a?", "pkgs/a"));
        assert!(glob_match("pkgs/*", "pkgs/café"));
        assert!(glob_match("pkgs/caf?", "pkgs/café"));
        assert!(glob_match("**/tests", "a/b/tests"));
    }

    #[test]
    fn reads_scripts_and_license_policy() {
        let tmp = TempDir::new("scripts");
        let project = project_with(
            &tmp.0,
            "[project]\nname = \"t\"\n[tool.vivar.scripts]\ntest = \"pytest -x\"\n[tool.vivar.policy]\nallow-licenses = [\"MIT\"]\nlicense-exceptions = [\"Legacy_Pkg\"]\nrequire-hashes = true\n",
        );
        assert_eq!(project.script("test").as_deref(), Some("pytest -x"));
        assert_eq!(project.script("nope"), None);
        let policy = project.own_policy();
        assert_eq!(policy.allow_licenses, Some(vec!["MIT".to_owned()]));
        assert_eq!(policy.license_exceptions, vec!["legacy-pkg"]);
        assert!(policy.require_hashes);
    }

    #[test]
    fn finds_workspace_root_for_members() {
        let tmp = TempDir::new("workspace");
        let root = &tmp.0;
        fs::write(
            root.join(PYPROJECT),
            "[project]\nname = \"ws\"\n[tool.uv.workspace]\nmembers = [\"pkgs/*\"]\n[tool.vivar.policy]\ndeny = [\"root-denied\"]\n",
        )
        .unwrap();
        let member = root.join("pkgs").join("a");
        fs::create_dir_all(&member).unwrap();
        fs::write(
            member.join(PYPROJECT),
            "[project]\nname = \"a\"\n[tool.vivar.policy]\ndeny = [\"member-denied\"]\n",
        )
        .unwrap();
        let project = Project::find(&member.join("src")).unwrap().unwrap();
        assert_eq!(project.root, member);
        assert_eq!(project.venv_root(), root.as_path());
        let deny = project.policy().unwrap().deny;
        assert!(
            deny.contains(&"member-denied".to_owned()) && deny.contains(&"root-denied".to_owned())
        );
        let at_root = Project::find(root).unwrap().unwrap();
        assert!(at_root.workspace.is_none());
        assert_eq!(at_root.venv_root(), root.as_path());

        // A nested project outside the member globs keeps its own env.
        let stray = root.join("tools").join("x");
        fs::create_dir_all(&stray).unwrap();
        fs::write(stray.join(PYPROJECT), "[project]\nname = \"x\"\n").unwrap();
        let stray_project = Project::find(&stray).unwrap().unwrap();
        assert!(stray_project.workspace.is_none());
        assert_eq!(stray_project.venv_root(), stray.as_path());
    }
}
