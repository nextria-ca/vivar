//! Portable bundles: `vivar pack` archives a synced `.venv` together with the
//! exact Python it uses; `vivar unpack` extracts it on another machine of the
//! same OS/arch and rewrites the few absolute paths a venv bakes in, so
//! `source .venv/bin/activate` (or `.venv\Scripts\activate`) just works there.

use anyhow::{anyhow, bail, Context, Result};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use toml_edit::{value, DocumentMut};

pub const MANIFEST: &str = "vivar-bundle.toml";
pub use crate::venv::BIN as VENV_BIN;
/// `sha256  path` for every file whose bytes must survive the trip. Files that
/// `unpack` rewrites for the new location are left out.
pub const CHECKSUMS: &str = "vivar-bundle.sha256";
/// `sha256  path` for everything CHECKSUMS leaves out, as packed: the venv's
/// launchers and activate scripts, pyvenv.cfg, every symlink (hash of its
/// target) and the manifest. Checked before relocation; covered by the signature.
pub const INVENTORY: &str = "vivar-bundle.inventory";

/// Mirrors the tar excludes in `pack` so the checksum list and the archive agree.
fn excluded(rel: &Path, python_dir: &str, mm: &str, opts: PackOptions) -> bool {
    let parts: Vec<&str> = rel.iter().filter_map(|c| c.to_str()).collect();
    let name = parts.last().copied().unwrap_or("");
    if parts.iter().any(|p| {
        matches!(
            *p,
            "__pycache__" | ".pytest_cache" | ".mypy_cache" | ".ruff_cache" | ".hypothesis"
        )
    }) || name.ends_with(".pyc")
        || name.ends_with(".pyo")
    {
        return true;
    }
    if parts.first() == Some(&".venv") {
        if opts.host_cuda {
            let nvidia = parts.windows(4).any(|w| {
                w[0] == "site-packages" && w[1] == "nvidia" && matches!(w[3], "lib" | "bin")
            });
            if nvidia {
                return true;
            }
        }
        if parts.len() == 2 && matches!(parts[1], "CACHEDIR.TAG" | ".gitignore" | ".lock") {
            return true;
        }
        if !python_dir.is_empty() {
            return false;
        }
    }
    // A native prefix carries its Python inside `.venv`: the same baggage
    // is left out of it, except site-packages, which holds the project's packages.
    let python_dir = if python_dir.is_empty() {
        ".venv"
    } else {
        python_dir
    };
    if parts.first() == Some(&python_dir) {
        let unix = format!("python{mm}");
        let stdlib = parts.len() > 3 && parts[1] == "lib" && parts[2] == unix;
        let windows = parts.len() > 2 && parts[1] == "Lib";
        let dir = if stdlib {
            parts[3]
        } else if windows {
            parts[2]
        } else {
            ""
        };
        let keep_site = python_dir == ".venv" && dir == "site-packages";
        if matches!(dir, "test" | "site-packages" | "ensurepip" | "idlelib") && !keep_site {
            return true;
        }
        if parts.len() > 3 && matches!(parts[1], "lib" | "tcl") && parts[3] == "demos" {
            return true;
        }
        if parts.len() > 2 && parts[1] == "share" && parts[2] == "man" {
            return true;
        }
        if opts.slim && parts.len() == 3 && parts[1] == "lib" && name.starts_with("libpython") {
            return true;
        }
    }
    false
}

/// Files `unpack` relocates by rewriting: never hashed. The venv's bin is
/// `bin` or `Scripts` by the bundle's platform, not this machine's; a native
/// prefix also rewrites every file that holds its path (`native`).
fn relocated(rel: &Path, native: &std::collections::BTreeSet<String>) -> bool {
    let parts: Vec<&str> = rel.iter().filter_map(|c| c.to_str()).collect();
    parts.first() == Some(&".venv")
        && (parts.get(1) == Some(&"pyvenv.cfg")
            || (matches!(parts.get(1), Some(&"bin") | Some(&"Scripts")) && parts.len() == 3)
            || native.contains(&rel.to_string_lossy().replace('\\', "/")))
}

/// The members of `.venv` a native prefix rewrites when it moves.
fn native_relocated(root: &Path) -> std::collections::BTreeSet<String> {
    let venv = root.join(".venv");
    if !crate::nativedeps::is_prefix(&venv) {
        return Default::default();
    }
    crate::condalink::installed(&venv)
        .unwrap_or_default()
        .iter()
        .flat_map(|l| l.placeholders.iter().map(|(p, _, _)| format!(".venv/{p}")))
        .collect()
}

fn walk(base: &Path, rel: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    for entry in fs::read_dir(base.join(rel))?.flatten() {
        let child = rel.join(entry.file_name());
        let meta = entry.metadata()?;
        if meta.is_symlink() {
            continue;
        } else if meta.is_dir() {
            walk(base, &child, out)?;
        } else {
            out.push(child);
        }
    }
    Ok(())
}

/// Checksum list for everything `pack` archives, as members would appear.
fn checksums(
    root: &Path,
    python_root: &Path,
    python_dir: &str,
    mm: &str,
    opts: PackOptions,
) -> Result<String> {
    let mut files = Vec::new();
    walk(root, Path::new(".venv"), &mut files)?;
    for file in [
        "pyproject.toml",
        "uv.lock",
        ".python-version",
        crate::nativedeps::LOCKFILE,
    ] {
        if root.join(file).is_file() {
            files.push(PathBuf::from(file));
        }
    }
    let python_parent = python_root.parent().unwrap_or(python_root);
    if !python_dir.is_empty() {
        walk(python_parent, Path::new(python_dir), &mut files)?;
    }

    let native = native_relocated(root);
    let mut out = String::new();
    for rel in files {
        if excluded(&rel, python_dir, mm, opts) || relocated(&rel, &native) {
            continue;
        }
        let base = if !python_dir.is_empty() && rel.starts_with(python_dir) {
            python_parent
        } else {
            root
        };
        let digest = crate::sha256::file(&base.join(&rel))
            .with_context(|| format!("hashing {}", rel.display()))?;
        let member = rel.to_string_lossy().replace('\\', "/");
        out.push_str(&format!("{digest}  {member}\n"));
    }
    Ok(out)
}

/// The pre-relocation inventory for `root` (see [`INVENTORY`]).
fn inventory(
    root: &Path,
    python_root: &Path,
    python_dir: &str,
    mm: &str,
    opts: PackOptions,
    manifest: &[u8],
) -> Result<String> {
    let mut lines = Vec::new();
    let venv = root.join(".venv");
    let mut files: Vec<(String, PathBuf)> = Vec::new();
    if venv.join("pyvenv.cfg").is_file() {
        files.push((".venv/pyvenv.cfg".to_owned(), venv.join("pyvenv.cfg")));
    }
    for bin_name in ["bin", "Scripts"] {
        let Ok(entries) = fs::read_dir(venv.join(bin_name)) else {
            continue;
        };
        let mut entries: Vec<_> = entries.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for e in entries {
            if e.path().is_file() && !e.path().is_symlink() {
                files.push((
                    format!(".venv/{bin_name}/{}", e.file_name().to_string_lossy()),
                    e.path(),
                ));
            }
        }
    }
    for member in native_relocated(root) {
        files.push((member.clone(), root.join(&member)));
    }
    for (member, path) in files {
        let digest = crate::sha256::file(&path).with_context(|| format!("hashing {member}"))?;
        lines.push(format!("{digest}  {member}"));
    }
    let mut digest = crate::sha256::Sha256::new();
    digest.update(manifest);
    lines.push(format!(
        "{}  {MANIFEST}",
        crate::sha256::hex(&digest.finish())
    ));
    // Symlinks: the target string is what matters.
    let python_parent = python_root.parent().unwrap_or(python_root);
    let mut trees = vec![(root, Path::new(".venv"))];
    if !python_dir.is_empty() {
        trees.push((python_parent, Path::new(python_dir)));
    }
    for (base, start) in trees {
        let mut links = Vec::new();
        symlinks(base, start, &mut links)?;
        links.sort();
        for rel in links {
            if excluded(&rel, python_dir, mm, opts) {
                continue;
            }
            let target = fs::read_link(base.join(&rel))?;
            let mut h = crate::sha256::Sha256::new();
            h.update(target.to_string_lossy().as_bytes());
            lines.push(format!(
                "{}  link:{}",
                crate::sha256::hex(&h.finish()),
                rel.to_string_lossy().replace('\\', "/")
            ));
        }
    }
    Ok(lines.join("\n") + "\n")
}

fn symlinks(base: &Path, rel: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    for entry in fs::read_dir(base.join(rel))?.flatten() {
        let child = rel.join(entry.file_name());
        let meta = fs::symlink_metadata(entry.path())?;
        if meta.is_symlink() {
            out.push(child);
        } else if meta.is_dir() {
            symlinks(base, &child, out)?;
        }
    }
    Ok(())
}

/// Checks an extracted, not yet relocated bundle against its inventory.
fn verify_inventory(dir: &Path) -> Result<Vec<String>> {
    let text = fs::read_to_string(dir.join(INVENTORY))?;
    let mut bad = Vec::new();
    let hash_bytes = |b: &[u8]| {
        let mut h = crate::sha256::Sha256::new();
        h.update(b);
        crate::sha256::hex(&h.finish())
    };
    for (member, digest) in parse_checksums(&text) {
        let actual = if let Some(link) = member.strip_prefix("link:") {
            fs::read_link(dir.join(link))
                .ok()
                .map(|t| hash_bytes(t.to_string_lossy().as_bytes()))
        } else if member == MANIFEST {
            fs::read(dir.join(MANIFEST)).ok().map(|m| hash_bytes(&m))
        } else {
            crate::sha256::file(&dir.join(&member)).ok()
        };
        match actual {
            Some(a) if a == digest => {}
            Some(_) => bad.push(format!("{member} (modified)")),
            None => bad.push(format!("{member} (missing)")),
        }
    }
    // Launchers that aren't in the inventory were added after packing.
    if let Ok(entries) = fs::read_dir(dir.join(".venv").join(VENV_BIN)) {
        let listed: std::collections::HashSet<String> =
            parse_checksums(&text).into_iter().map(|(m, _)| m).collect();
        for e in entries.flatten() {
            let member = format!(".venv/{VENV_BIN}/{}", e.file_name().to_string_lossy());
            if e.path().is_file() && !e.path().is_symlink() && !listed.contains(&member) {
                bad.push(format!("{member} (not in the bundle)"));
            }
        }
    }
    Ok(bad)
}

/// Checks every file in a bundle directory against its checksum list. Returns
/// the mismatching or missing members; unlisted regular files count too.
pub fn verify_checksums(dir: &Path) -> Result<Vec<String>> {
    let list = fs::read_to_string(dir.join(CHECKSUMS))
        .with_context(|| format!("{} has no {CHECKSUMS}", dir.display()))?;
    let mut bad = Vec::new();
    let mut listed = std::collections::BTreeSet::new();
    for line in list.lines() {
        let Some((digest, member)) = line.split_once("  ") else {
            continue;
        };
        listed.insert(member.to_owned());
        match crate::sha256::file(&dir.join(member)) {
            Ok(actual) if actual == digest => {}
            Ok(_) => bad.push(format!("{member} (modified)")),
            Err(_) => bad.push(format!("{member} (missing)")),
        }
    }
    let manifest: DocumentMut = fs::read_to_string(dir.join(MANIFEST))?.parse()?;
    let python_dir = manifest
        .get("python-dir")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let mm = major_minor(
        manifest
            .get("python")
            .and_then(|v| v.as_str())
            .unwrap_or(""),
    );
    let mut files = Vec::new();
    walk(dir, Path::new(".venv"), &mut files)?;
    if !python_dir.is_empty() && dir.join(python_dir).is_dir() {
        walk(dir, Path::new(python_dir), &mut files)?;
    }
    let native = native_relocated(dir);
    for rel in files {
        let member = rel.to_string_lossy().replace('\\', "/");
        // A slim bundle legitimately lacks libpython; anything else unlisted is foreign.
        let lenient = PackOptions {
            slim: true,
            host_cuda: true,
            ..PackOptions::default()
        };
        if !listed.contains(&member)
            && !excluded(&rel, python_dir, &mm, lenient)
            && !relocated(&rel, &native)
        {
            bad.push(format!("{member} (not in the bundle)"));
        }
    }
    Ok(bad)
}

/// `vivar diff`: what changed between two bundles (archives or unpacked/project dirs).
pub fn diff(a: &Path, b: &Path) -> Result<String> {
    let tmp = std::env::temp_dir().join(format!("vivar-diff-{}", std::process::id()));
    let result = (|| {
        let (ma, la) = metadata_of(a, &tmp.join("a"))?;
        let (mb, lb) = metadata_of(b, &tmp.join("b"))?;
        let mut out = String::new();
        for key in ["python", "platform"] {
            let (va, vb) = (
                ma.get(key).cloned().unwrap_or_default(),
                mb.get(key).cloned().unwrap_or_default(),
            );
            if va != vb {
                out.push_str(&format!("{key}: {va} -> {vb}\n"));
            }
        }
        // Every variant counts: a forked lock can pin two versions of one package.
        let versions = |lock: &crate::lock::Lock| {
            let mut map: std::collections::BTreeMap<String, std::collections::BTreeSet<String>> =
                Default::default();
            for p in &lock.packages {
                map.entry(p.name.clone())
                    .or_default()
                    .insert(p.version.clone());
            }
            map
        };
        let (va, vb) = (versions(&la), versions(&lb));
        let joined = |set: &std::collections::BTreeSet<String>| {
            set.iter().cloned().collect::<Vec<_>>().join("/")
        };
        for (name, new) in &vb {
            match va.get(name) {
                None => out.push_str(&format!("+ {name} {}\n", joined(new))),
                Some(old) if old != new => {
                    out.push_str(&format!("~ {name} {} -> {}\n", joined(old), joined(new)))
                }
                _ => {}
            }
        }
        for (name, old) in &va {
            if !vb.contains_key(name) {
                out.push_str(&format!("- {name} {}\n", joined(old)));
            }
        }
        Ok(out)
    })();
    let _ = fs::remove_dir_all(&tmp);
    result
}

/// Manifest fields and lockfile of a bundle archive or a directory.
fn metadata_of(
    path: &Path,
    scratch: &Path,
) -> Result<(
    std::collections::BTreeMap<String, String>,
    crate::lock::Lock,
)> {
    let dir = if path.is_dir() {
        path.to_path_buf()
    } else {
        fs::create_dir_all(scratch)?;
        let status = Command::new("tar")
            .arg("-xf")
            .arg(path)
            .arg("-C")
            .arg(scratch)
            .args([MANIFEST, crate::lock::LOCKFILE])
            .status()
            .context("failed to run `tar`")?;
        if !status.success() {
            bail!("{} is not a vivar bundle", path.display());
        }
        scratch.to_path_buf()
    };
    let mut fields = std::collections::BTreeMap::new();
    if let Ok(text) = fs::read_to_string(dir.join(MANIFEST)) {
        let doc: DocumentMut = text.parse().context("parsing bundle manifest")?;
        for (k, v) in doc.iter() {
            if let Some(v) = v.as_str() {
                fields.insert(k.to_owned(), v.to_owned());
            }
        }
    } else if let Ok(version) = pyvenv_cfg(&dir.join(".venv"), "version_info") {
        fields.insert("python".to_owned(), version);
        fields.insert("platform".to_owned(), platform());
    }
    let lock = crate::lock::Lock::read(&dir)?;
    Ok((fields, lock))
}

/// This machine as a bundle names it: `linux-x86_64`, `macos-aarch64`, `windows-x86_64`.
pub fn platform() -> String {
    format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH)
}

/// The platform a bundle (archive or directory) was built for, from its manifest.
pub fn platform_of(path: &Path) -> Result<String> {
    let tmp = std::env::temp_dir().join(format!("vivar-platform-{}", std::process::id()));
    let result = metadata_of(path, &tmp).map(|(fields, _)| {
        fields
            .get("platform")
            .cloned()
            .unwrap_or_else(|| "unknown".to_owned())
    });
    let _ = fs::remove_dir_all(&tmp);
    result
}

// ---------------------------------------------------------------------------
// Static verification: what can be checked of a bundle built for another
// machine without running anything from it.

/// One finding: `error` or `warning`, what it is about, and the detail.
pub type Finding = (&'static str, String, String);

pub struct StaticReport {
    pub platform: String,
    pub python: String,
    pub packages: usize,
    pub findings: Vec<Finding>,
}

impl StaticReport {
    pub fn errors(&self) -> usize {
        self.findings.iter().filter(|f| f.0 == "error").count()
    }

    /// The same shape `verify` prints for a live check, marked static.
    pub fn json(&self, path: &Path) -> String {
        let findings: Vec<String> = self
            .findings
            .iter()
            .map(|(level, subject, detail)| {
                format!(
                    "{{\"level\": {}, \"subject\": {}, \"detail\": {}}}",
                    crate::json::quote(level),
                    crate::json::quote(subject),
                    crate::json::quote(detail)
                )
            })
            .collect();
        format!(
            "{{\n  \"venv\": {},\n  \"python\": {},\n  \"platform\": {},\n  \"static\": true,\n  \"packages\": {},\n  \"ok\": {},\n  \"findings\": [{}]\n}}\n",
            crate::json::quote(&path.display().to_string()),
            crate::json::quote(&self.python),
            crate::json::quote(&self.platform),
            self.packages,
            self.packages.saturating_sub(self.errors()),
            findings.join(", ")
        )
    }

    pub fn text(&self) -> String {
        let mut out = format!(
            "static check of a {} bundle (Python {}); imports, native libraries and the GPU are checked by `vivar verify` on that machine\n",
            self.platform, self.python
        );
        for (level, subject, detail) in &self.findings {
            let tag = if *level == "error" { "ERR" } else { "WARN" };
            out.push_str(&format!("  {tag:4} {subject}: {detail}\n"));
        }
        let warnings = self.findings.len() - self.errors();
        out.push_str(&format!(
            "summary: {} packages, {} errors, {} warnings\n",
            self.packages,
            self.errors(),
            warnings
        ));
        out
    }
}

/// Checks a bundle built for another platform: integrity against its
/// checksum lists, the Python and venv layout for that platform, every
/// package's wheel tags and compiled extensions against it, and the
/// launchers' interpreter paths. `path` is an archive or a bundle directory.
pub fn verify_static(path: &Path) -> Result<StaticReport> {
    let tmp = std::env::temp_dir().join(format!("vivar-static-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    let result = (|| {
        let (dir, from_archive) = if path.is_dir() {
            (absolute(path)?, false)
        } else {
            fs::create_dir_all(&tmp)?;
            extract(path, &tmp)?;
            (tmp.clone(), true)
        };
        static_checks(&dir, from_archive)
    })();
    let _ = fs::remove_dir_all(&tmp);
    result
}

fn static_checks(dir: &Path, from_archive: bool) -> Result<StaticReport> {
    let manifest = manifest_of(dir)?;
    let field = |k: &str| {
        manifest
            .get(k)
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_owned()
    };
    let platform = field("platform");
    let python = field("python");
    let python_dir = field("python-dir");
    let mm = major_minor(&python);
    let (os, arch) = platform
        .split_once('-')
        .ok_or_else(|| anyhow!("the bundle manifest names no platform"))?;
    let windows = os == "windows";
    let mut findings: Vec<Finding> = Vec::new();
    let mut err = |subject: &str, detail: String| {
        findings.push(("error", subject.to_owned(), detail));
    };

    // 1. Integrity: the checksum list always; the pre-relocation inventory
    // for an archive, and for a directory still sitting as `pack` left it
    // (an unpacked bundle's launchers and pyvenv.cfg were rewritten).
    for bad in verify_checksums(dir)? {
        err("integrity", format!("{bad} since the bundle was packed"));
    }
    let unrelocated = from_archive
        || pyvenv_cfg(&dir.join(".venv"), "home").ok().as_deref()
            == Some(field("python-home").as_str());
    if unrelocated {
        if dir.join(INVENTORY).is_file() {
            for bad in verify_inventory(dir)? {
                err("integrity", format!("{bad} since the bundle was packed"));
            }
        } else if from_archive {
            err("integrity", format!("the bundle has no {INVENTORY}"));
        }
    }

    // 2. The interpreter and the venv around it.
    let interpreter = if windows {
        dir.join(&python_dir).join("python.exe")
    } else {
        dir.join(&python_dir)
            .join("bin")
            .join(format!("python{mm}"))
    };
    if python_dir.is_empty() || !interpreter.is_file() {
        err(
            "python",
            format!("the bundle has no interpreter at {}", interpreter.display()),
        );
    }
    let site = if windows {
        dir.join(".venv").join("Lib").join("site-packages")
    } else {
        dir.join(".venv")
            .join("lib")
            .join(format!("python{mm}"))
            .join("site-packages")
    };
    if !site.is_dir() {
        err(
            "venv",
            format!("no site-packages for Python {mm} at {}", site.display()),
        );
    }
    let bin = dir
        .join(".venv")
        .join(if windows { "Scripts" } else { "bin" });
    let launcher = bin.join(if windows { "python.exe" } else { "python" });
    // On Unix the launcher is a symlink that dangles until `unpack` relocates it.
    if fs::symlink_metadata(&launcher).is_err() {
        err(
            "venv",
            format!("no interpreter launcher at {}", launcher.display()),
        );
    }

    // 3. Every package's wheel tags fit the platform.
    let target = crate::wheelhouse::Target::new(Some(&platform), &mm)?;
    let mut packages = 0;
    let mut cuda = false;
    if let Ok(entries) = fs::read_dir(&site) {
        let mut dists: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|e| e == "dist-info"))
            .collect();
        dists.sort();
        for info in dists {
            packages += 1;
            let stem = info
                .file_stem()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
            if stem.starts_with("nvidia_") || stem.starts_with("nvidia-") {
                cuda = true;
            }
            let Ok(wheel) = fs::read_to_string(info.join("WHEEL")) else {
                continue; // editable or hand-made: nothing compiled to check
            };
            let tags: Vec<&str> = wheel
                .lines()
                .filter_map(|l| l.strip_prefix("Tag:"))
                .map(str::trim)
                .collect();
            if tags.is_empty() {
                continue;
            }
            let fits = tags
                .iter()
                .any(|t| target.score(&format!("{stem}-{t}.whl")).is_some());
            if !fits {
                err(
                    &stem.replace('_', "-"),
                    format!(
                        "built for {}, not {platform} on Python {mm}",
                        tags.join(", ")
                    ),
                );
            }
        }
    }

    // 4. Compiled extensions carry their interpreter and platform in their name.
    let mut files = Vec::new();
    if site.is_dir() {
        walk(dir, site.strip_prefix(dir).unwrap_or(&site), &mut files)?;
    }
    for rel in &files {
        let name = rel.file_name().unwrap_or_default().to_string_lossy();
        let Some(problem) = extension_mismatch(&name, os, arch, &mm) else {
            continue;
        };
        err(&rel.to_string_lossy().replace('\\', "/"), problem);
    }

    // 5. Launchers point into this venv (as packed, or as relocated).
    let mut venv_paths = vec![
        field("venv"),
        dir.join(".venv").to_string_lossy().into_owned(),
    ];
    // The same directory may be spelled through a symlink (`/var` on macOS).
    if let Ok(real) = fs::canonicalize(dir.join(".venv")) {
        venv_paths.push(real.to_string_lossy().into_owned());
    }
    if let Ok(entries) = fs::read_dir(&bin) {
        let mut entries: Vec<_> = entries.flatten().map(|e| e.path()).collect();
        entries.sort();
        for path in entries {
            if !path.is_file() || path.is_symlink() {
                continue;
            }
            let name = path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
            let mut head = [0u8; 512];
            let read = fs::File::open(&path)
                .and_then(|mut f| std::io::Read::read(&mut f, &mut head))
                .unwrap_or(0);
            let first = String::from_utf8_lossy(&head[..read]);
            let first = first.lines().next().unwrap_or("");
            if let Some(interp) = first.strip_prefix("#!") {
                let interp = interp.split_whitespace().next().unwrap_or("");
                // Only a Python interpreter has to be the bundle's own; a
                // shell script, an `env` shebang or the `#!python` placeholder
                // of vivar's Windows scripts point nowhere in particular.
                let is_python = Path::new(interp)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("python"))
                    && (interp.starts_with('/') || interp.contains(":\\"));
                let own = venv_paths
                    .iter()
                    .any(|v| !v.is_empty() && interp.starts_with(v.as_str()))
                    || Path::new(interp)
                        .parent()
                        .and_then(|d| fs::canonicalize(d).ok())
                        .zip(fs::canonicalize(dir.join(".venv")).ok())
                        .is_some_and(|(i, v)| i.starts_with(v));
                if is_python && !own {
                    err(
                        &name,
                        format!("shebang points outside the bundle at {interp}"),
                    );
                }
            }
            if windows {
                if let Some(stem) = name.strip_suffix("-script.py") {
                    if !bin.join(format!("{stem}.cmd")).is_file() {
                        err(&name, "has no .cmd shim beside it".to_owned());
                    }
                }
            }
        }
    }

    // 6. What only the target can tell.
    if cuda || field("host-cuda") == "true" {
        findings.push((
            "warning",
            "cuda".to_owned(),
            if manifest.get("host-cuda").and_then(|v| v.as_bool()) == Some(true) {
                "packed with --use-host-cuda: the target supplies the CUDA libraries, and `vivar verify` there checks the driver".to_owned()
            } else {
                "CUDA packages need an NVIDIA driver on the target; `vivar verify` there checks it".to_owned()
            },
        ));
    }
    Ok(StaticReport {
        platform,
        python,
        packages,
        findings,
    })
}

/// Why a compiled extension's file name does not fit the platform, if it does not.
fn extension_mismatch(name: &str, os: &str, arch: &str, mm: &str) -> Option<String> {
    let (stem, ext) = name.rsplit_once('.')?;
    match ext {
        "pyd" if os != "windows" => return Some(format!("a Windows extension in a {os} bundle")),
        "so" if os == "windows" => return Some("a Unix extension in a windows bundle".to_owned()),
        "so" | "pyd" => {}
        _ => return None,
    }
    // `mod.cpython-312-x86_64-linux-gnu.so`, `mod.cp312-win_amd64.pyd`, `mod.abi3.so`.
    let tag = stem.rsplit('.').next().unwrap_or("");
    let digits = mm.replace('.', "");
    if let Some(rest) = tag.strip_prefix("cpython-") {
        let (ver, plat) = rest.split_once('-').unwrap_or((rest, ""));
        if ver.trim_end_matches('t') != digits {
            return Some(format!("built for CPython {ver}, not {mm}"));
        }
        // Linux names carry the arch (`x86_64-linux-gnu`); macOS is just `darwin`.
        let fits = match os {
            "linux" => plat.contains("linux") && plat.contains(arch),
            "macos" => plat == "darwin",
            _ => false,
        };
        if !plat.is_empty() && !fits {
            return Some(format!("built for {plat}, not {os}-{arch}"));
        }
    } else if let Some(rest) = tag.strip_prefix("cp") {
        let (ver, plat) = rest.split_once('-').unwrap_or((rest, ""));
        if ver.chars().all(|c| c.is_ascii_digit()) && !ver.is_empty() && ver != digits {
            return Some(format!("built for CPython {ver}, not {mm}"));
        }
        let want = if arch == "x86_64" {
            "win_amd64"
        } else {
            "win_arm64"
        };
        if plat.starts_with("win_") && plat != want {
            return Some(format!("built for {plat}, not {want}"));
        }
    }
    None
}

/// Absolute path without symlink resolution and without Windows' `\\?\`
/// prefix, which Python and activate scripts don't cope with.
pub fn absolute(path: &Path) -> Result<PathBuf> {
    Ok(strip_verbatim(std::path::absolute(path)?))
}

fn strip_verbatim(path: PathBuf) -> PathBuf {
    match path.to_str().and_then(|s| s.strip_prefix(r"\\?\")) {
        Some(rest) if !rest.starts_with("UNC") => PathBuf::from(rest),
        _ => path,
    }
}

/// A `key = value` line of `.venv/pyvenv.cfg`.
fn pyvenv_cfg(venv: &Path, key: &str) -> Result<String> {
    let path = venv.join("pyvenv.cfg");
    let text = fs::read_to_string(&path)
        .with_context(|| format!("reading {}; is the environment synced?", path.display()))?;
    text.lines()
        .filter_map(|l| l.split_once('='))
        .find(|(k, _)| k.trim() == key)
        .map(|(_, v)| v.trim().to_owned())
        .ok_or_else(|| anyhow!("{} has no `{key}` entry", path.display()))
}

/// The python-build-standalone root behind a venv's `home`: `home` itself on
/// Windows, its parent (`…/bin`) elsewhere. Resolves uv's `cpython-3.12-…`
/// minor-version link to the real `cpython-3.12.x-…` directory.
fn python_root(home: &Path) -> Result<PathBuf> {
    let real = fs::canonicalize(home)
        .map(strip_verbatim)
        .with_context(|| format!("resolving Python home {}", home.display()))?;
    real.ancestors()
        .take(2)
        .find(|dir| {
            dir.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("cpython-"))
        })
        .map(Path::to_path_buf)
        .ok_or_else(|| {
            anyhow!(
                "the environment uses {}, which is not a relocatable vivar-managed Python; \
                 run `vivar python install <version>` and `vivar sync`, then pack again",
                home.display()
            )
        })
}

/// Archives `<root>/.venv`, the project files, and the Python install the venv
/// points at. Returns the archive path.
/// What to leave out of a bundle and how to compress it.
#[derive(Debug, Clone, Copy, Default)]
pub struct PackOptions {
    /// Drop libpython (only embedders need it).
    pub slim: bool,
    /// zstd instead of gzip: several times faster on multi-GB environments.
    pub zstd: bool,
    /// Drop the NVIDIA libraries from `nvidia-*` wheels; the target supplies CUDA.
    pub host_cuda: bool,
    /// Authenticate the bundle with the org's bundle key (`vivar key generate`).
    pub sign: bool,
}

/// The files a bundle is made from.
struct Tree {
    root: PathBuf,
    python_root: PathBuf,
    python_dir: String,
    version: String,
    /// The venv and Python paths as recorded in the manifest, which `unpack`
    /// rewrites to the destination.
    venv: String,
    home: String,
    platform: String,
}

pub fn pack(root: &Path, name: &str, output: Option<&Path>, opts: PackOptions) -> Result<PathBuf> {
    let venv = root.join(".venv");
    let home = PathBuf::from(pyvenv_cfg(&venv, "home")?);
    let version = pyvenv_cfg(&venv, "version_info")?;
    if crate::nativedeps::is_prefix(&venv) {
        // The prefix carries its own Python; nothing else travels.
        let tree = Tree {
            root: root.to_path_buf(),
            python_root: venv.clone(),
            python_dir: String::new(),
            version,
            venv: venv.to_string_lossy().into_owned(),
            home: home.to_string_lossy().into_owned(),
            platform: platform(),
        };
        return archive(&tree, name, output, opts);
    }
    let python_root = python_root(&home)?;
    let python_dir = python_root
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| anyhow!("unexpected Python root {}", python_root.display()))?
        .to_owned();
    if opts.slim {
        refuse_slim_for_shared_libpython(&python_root, &major_minor(&version))?;
    }
    let tree = Tree {
        root: root.to_path_buf(),
        python_root,
        python_dir,
        version,
        venv: venv.to_string_lossy().into_owned(),
        home: home.to_string_lossy().into_owned(),
        platform: platform(),
    };
    archive(&tree, name, output, opts)
}

/// `--slim` leaves libpython out, which is only safe when the interpreter
/// does not load it: a dynamically linked Python names `libpython3.X` among
/// the libraries it needs, and that name is in its binary.
fn refuse_slim_for_shared_libpython(python_root: &Path, mm: &str) -> Result<()> {
    let exe = if cfg!(windows) {
        python_root.join("python.exe")
    } else {
        python_root.join("bin").join(format!("python{mm}"))
    };
    let Ok(bytes) = fs::read(&exe) else {
        return Ok(());
    };
    let needle = b"libpython";
    let dynamic = bytes.windows(needle.len()).any(|w| w == needle);
    if dynamic {
        bail!(
            "{} loads libpython at run time, so --slim would leave the interpreter unable to start; pack without --slim",
            exe.display()
        );
    }
    Ok(())
}

/// Paths inside a cross-built bundle are recorded under this root; `unpack`
/// rewrites them, exactly as it does for a bundle packed in place.
const FAKE_ROOT: &str = "/vivar-bundle";

/// Builds a bundle for another Linux or macOS machine: its Python build is
/// downloaded, its wheels laid out by the backend, and the venv assembled by
/// hand. Nothing from the target platform is executed.
#[allow(clippy::too_many_arguments)]
pub fn pack_for_target(
    backend: &dyn crate::backend::Backend,
    policy: &crate::project::Policy,
    root: &Path,
    name: &str,
    output: Option<&Path>,
    os: &str,
    arch: &str,
    python: &str,
    profile: Option<&str>,
    opts: PackOptions,
) -> Result<PathBuf> {
    if !cfg!(unix) {
        bail!("cross-target bundles can be built on Linux or macOS hosts only");
    }
    let stage = std::env::temp_dir().join(format!("vivar-xpack-{}", std::process::id()));
    let _ = fs::remove_dir_all(&stage);
    fs::create_dir_all(&stage)?;
    let result = build_for_target(
        backend, policy, root, name, output, os, arch, python, profile, opts, &stage,
    );
    let _ = fs::remove_dir_all(&stage);
    result
}

#[allow(clippy::too_many_arguments)]
fn build_for_target(
    backend: &dyn crate::backend::Backend,
    policy: &crate::project::Policy,
    root: &Path,
    name: &str,
    output: Option<&Path>,
    os: &str,
    arch: &str,
    python: &str,
    profile: Option<&str>,
    opts: PackOptions,
    stage: &Path,
) -> Result<PathBuf> {
    // 1. The interpreter the bundle will run on.
    let (key, version) = crate::python::download_for(os, arch, python, stage)?;
    let [major, minor, patch] = version;
    let mm = format!("{major}.{minor}");

    // 2. The locked packages, laid out for the target by the backend. A
    // Windows bundle always uses vivar's own layout: its console scripts are
    // `.cmd` shims beside `python.exe`, which need no launcher binaries.
    let venv_dir = stage.join(".venv");
    let windows = os == "windows";
    let site = if windows {
        venv_dir.join("Lib").join("site-packages")
    } else {
        venv_dir
            .join("lib")
            .join(format!("python{mm}"))
            .join("site-packages")
    };
    fs::create_dir_all(&site)?;
    let full = format!("{major}.{minor}.{patch}");
    let native;
    let backend: &dyn crate::backend::Backend = if windows {
        native = crate::native::NativeBackend::new(policy);
        &native
    } else {
        backend
    };
    backend.install_for_target(
        root,
        &crate::python::triple_for(os, arch),
        &full,
        profile,
        &site,
    )?;

    // 3. A venv around them, with the paths unpack will rewrite.
    let fake_venv = format!("{FAKE_ROOT}/.venv");
    let fake_home = if windows {
        format!("{FAKE_ROOT}/{key}")
    } else {
        format!("{FAKE_ROOT}/{key}/bin")
    };
    let bin_name = if windows { "Scripts" } else { "bin" };
    let bin = venv_dir.join(bin_name);
    fs::create_dir_all(&bin)?;
    if windows {
        // CPython's own venv launchers from the bundled Python: they read
        // pyvenv.cfg and start `home\python.exe`, wherever the bundle lands.
        let launchers = stage
            .join(&key)
            .join("Lib")
            .join("venv")
            .join("scripts")
            .join("nt");
        for exe in ["python.exe", "pythonw.exe"] {
            fs::copy(launchers.join(exe), bin.join(exe)).with_context(|| {
                format!("copying the venv launcher from {}", launchers.display())
            })?;
        }
        // Console-script shims and their bodies move beside python.exe as they
        // are: a shim finds python.exe relative to itself.
        if let Ok(entries) = fs::read_dir(site.join("bin")) {
            for entry in entries.flatten() {
                fs::rename(entry.path(), bin.join(entry.file_name()))?;
            }
            fs::remove_dir_all(site.join("bin"))?;
        }
    }
    #[cfg(unix)]
    if !windows {
        use std::os::unix::fs::symlink;
        symlink(format!("{fake_home}/python{mm}"), bin.join("python"))?;
        symlink("python", bin.join("python3"))?;
        symlink("python", bin.join(format!("python{mm}")))?;
        if os == "linux" {
            symlink("lib", venv_dir.join("lib64"))?;
        }
    }
    {
        // Wheel data that belongs beside site-packages, not inside it. RECORD
        // files follow, so metadata lookups and uninstalls still find it.
        // site-packages sits two levels below the venv on Windows, three elsewhere.
        let up = if windows { "../../" } else { "../../../" };
        let mut moved = Vec::new();
        for dir in ["share", "include", "etc"] {
            let from = site.join(dir);
            if from.is_dir() && !from.join("__init__.py").exists() {
                let to = venv_dir.join(dir);
                fs::create_dir_all(&to)?;
                for entry in fs::read_dir(&from)?.flatten() {
                    fs::rename(entry.path(), to.join(entry.file_name()))?;
                }
                fs::remove_dir_all(&from)?;
                moved.push(dir);
            }
        }
        if !moved.is_empty() {
            for entry in fs::read_dir(&site)?.flatten() {
                let record = entry.path().join("RECORD");
                let Ok(text) = fs::read_to_string(&record) else {
                    continue;
                };
                let rewritten: String = text
                    .lines()
                    .map(
                        |line| match moved.iter().find(|d| line.starts_with(&format!("{d}/"))) {
                            Some(_) => format!("{up}{line}\n"),
                            None => format!("{line}\n"),
                        },
                    )
                    .collect();
                if rewritten != text {
                    fs::write(&record, rewritten)?;
                }
            }
        }
    }
    #[cfg(unix)]
    if !windows {
        use std::os::unix::fs::PermissionsExt;
        // uv's --target writes console scripts under site-packages/bin with a
        // host shebang; they belong in the venv's bin, pointing at its python.
        if let Ok(entries) = fs::read_dir(site.join("bin")) {
            for entry in entries.flatten() {
                let dest = bin.join(entry.file_name());
                let data = fs::read(entry.path())?;
                let first_line = data.split(|b| *b == b'\n').next().unwrap_or(&[]);
                let python_shebang =
                    data.starts_with(b"#!") && first_line.windows(6).any(|w| w == b"python");
                // A host path with spaces makes uv emit a 3-line `#!/bin/sh` trampoline
                // (`'''exec' "<python>" "$0" "$@"`) ahead of the Python code.
                let sh_trampoline =
                    data.starts_with(b"#!/bin/sh") && data.windows(8).any(|w| w == b"'''exec'");
                // Only Python launchers point at the venv; a real shell script stays as is.
                if python_shebang || sh_trampoline {
                    let skip = if sh_trampoline { 3 } else { 1 };
                    let body: Vec<u8> = data
                        .split_inclusive(|b| *b == b'\n')
                        .skip(skip)
                        .flatten()
                        .copied()
                        .collect();
                    let mut script = format!("#!{fake_venv}/bin/python\n").into_bytes();
                    script.extend_from_slice(&body);
                    fs::write(&dest, script)?;
                } else {
                    fs::write(&dest, data)?;
                }
                fs::set_permissions(&dest, fs::Permissions::from_mode(0o755))?;
            }
            fs::remove_dir_all(site.join("bin"))?;
        }
    }
    fs::write(
        venv_dir.join("pyvenv.cfg"),
        format!(
            "home = {fake_home}\nimplementation = CPython\nversion = {v}\nversion_info = {v}\n\
             include-system-site-packages = false\nprompt = {name}\ncreated-by = vivar {}\n",
            env!("CARGO_PKG_VERSION"),
            v = format!("{major}.{minor}.{patch}"),
        ),
    )?;
    crate::venv::write_activate_scripts(&bin, &fake_venv, name, bin_name, windows)?;
    crate::venv::mark_profile(stage, profile);
    // The same license policy a local sync enforces, on what was actually staged.
    crate::licenses::check_site(
        &site,
        policy.allow_licenses.as_deref(),
        &policy.license_exceptions,
    )?;

    // 4. The project files, so the bundle is a project too.
    for file in [
        "pyproject.toml",
        "uv.lock",
        ".python-version",
        crate::nativedeps::LOCKFILE,
    ] {
        if root.join(file).is_file() {
            fs::copy(root.join(file), stage.join(file))?;
        }
    }

    let tree = Tree {
        root: stage.to_path_buf(),
        python_root: stage.join(&key),
        python_dir: key,
        version: format!("{major}.{minor}.{patch}"),
        venv: fake_venv,
        home: fake_home,
        platform: format!("{os}-{arch}"),
    };
    archive(&tree, name, output, opts)
}

/// What a standalone folder records about how it was made. No date: the same
/// locks give the same folder.
pub const STANDALONE: &str = "vivar-env.toml";

/// Builds the project as one folder that runs from wherever it is copied to:
/// the target's Python at the root, the locked packages in that Python's own
/// site-packages, native packages in the same tree. No file is given a path of
/// this machine and no launcher is patched, so nothing has to be unpacked,
/// rewritten or run at the destination, and executables can be signed once
/// here. `output` is the folder to make, or a `.tar` (not compressed) of it.
#[allow(clippy::too_many_arguments)]
pub fn pack_standalone(
    policy: &crate::project::Policy,
    project: &crate::project::Project,
    output: Option<&Path>,
    os: &str,
    arch: &str,
    python: &str,
    profile: Option<&str>,
) -> Result<PathBuf> {
    if os != "windows" {
        bail!("--standalone makes folders for Windows targets only (Unix console scripts need an absolute path)");
    }
    let output = absolute(
        &output
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from(format!("{}-{os}-{arch}", project.name()))),
    )?;
    if fs::symlink_metadata(&output).is_ok() {
        bail!(
            "{} is already there; remove it or name another output",
            output.display()
        );
    }
    let as_tar = output.extension().is_some_and(|e| e == "tar");
    let parent = output.parent().context("the output has no parent")?;
    fs::create_dir_all(parent)?;
    // Built beside the output, then renamed: a failed build leaves nothing
    // that looks finished. The directory is new, so it is ours to remove.
    let stage = new_dir(parent)?;
    let made = standalone_tree(policy, project, os, arch, python, profile, &stage).and_then(
        |(tree, version, files)| {
            let built = match as_tar {
                true => plain_tar(&tree, &output)?,
                false => tree,
            };
            fs::rename(&built, &output)?;
            Ok((version, files))
        },
    );
    let _ = fs::remove_dir_all(&stage);
    let (version, files) = made?;
    println!(
        "Built {} (Python {version}, {files} files). Copy it anywhere and run its python.exe; no unpack step",
        output.display()
    );
    Ok(output)
}

/// Makes a directory in `parent` that was not there before.
fn new_dir(parent: &Path) -> Result<PathBuf> {
    let pid = std::process::id();
    for n in 0..1000 {
        let dir = parent.join(format!(".vivar-standalone-{pid}-{n}"));
        match fs::create_dir(&dir) {
            Ok(()) => return Ok(dir),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e).with_context(|| format!("creating {}", dir.display())),
        }
    }
    bail!("no free directory name in {}", parent.display())
}

/// Native tools and DLLs are in directories Windows does not search, and some
/// need a variable to find their data; conda's activate scripts see to both,
/// and a standalone folder has none. This module does, loaded by its `.pth`
/// file whenever the folder's Python starts.
fn startup_module(env: &[(String, String)]) -> String {
    let env: String = env
        .iter()
        .map(|(k, v)| format!("    {}: {},\n", py_str(k), py_str(v)))
        .collect();
    format!(
        r#""""Lets this folder's Python, and what it starts, find the native files beside it."""
import os
import sys

_ENV = {{
{env}}}

for _name, _value in _ENV.items():
    os.environ[_name] = _value.replace("{{root}}", sys.prefix)

for _dir in (r"Library\usr\bin", r"Library\mingw-w64\bin", r"Library\bin"):
    _dir = os.path.join(sys.prefix, _dir)
    if os.path.isdir(_dir):
        _path = os.environ.get("PATH", "")
        if _dir.lower() not in _path.lower().split(os.pathsep):
            os.environ["PATH"] = _dir + os.pathsep + _path if _path else _dir
        if hasattr(os, "add_dll_directory"):
            os.add_dll_directory(_dir)
"#
    )
}

/// `s` as a Python string literal.
fn py_str(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' | '\\' => out.extend(['\\', c]),
            c if (c as u32) < 0x20 || c == '\u{7f}' => {
                out.push_str(&format!("\\x{:02x}", c as u32))
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Python runs the `.pth` files of a folder in the order of their names; this
/// one goes before any that a package ships.
const STARTUP_FILE: &str = "00_vivar_native.pth";

/// Runs before anything is imported from the folder's site-packages. The
/// user's own site-packages come first on the path, where they would stand in
/// for what is shipped (and for the module itself), so they go. One line, and
/// names only through defaults: that is what a `.pth` file can hold. Python
/// has read that folder's own `.pth` files by then; only `PYTHONNOUSERSITE`
/// or `-s` keeps those out.
const STARTUP_LINE: &str = "import os, site, sys; site.ENABLE_USER_SITE = False; sys.path[:] = filter(lambda p, n=os.path.normcase, u=os.path.abspath(str(site.USER_SITE)): n(p) != n(u), sys.path); import vivar_native\n";

fn standalone_tree(
    policy: &crate::project::Policy,
    project: &crate::project::Project,
    os: &str,
    arch: &str,
    python: &str,
    profile: Option<&str>,
    stage: &Path,
) -> Result<(PathBuf, String, usize)> {
    let root = project.venv_root();
    let tree = stage.join("env");
    let subdir = crate::condaindex::subdir_for(&format!("{os}-{arch}"))?;
    let native = crate::nativedeps::declared(project);
    if native && crate::nativedeps::native_python(project) {
        bail!("--standalone brings its own Python; set `native-python = false` under `[tool.vivar]` and run `vivar lock` so the native packages come without one");
    }
    if native && !crate::nativedeps::lock_covers(project, &subdir) {
        bail!(
            "{} does not match the native dependencies for {subdir}; run `vivar lock`",
            crate::nativedeps::LOCKFILE
        );
    }

    // 1. The interpreter, at the root of the folder.
    let (key, [a, b, c]) = crate::python::download_for(os, arch, python, stage)?;
    let version = format!("{a}.{b}.{c}");
    fs::rename(stage.join(&key), &tree)?;
    // The runtime's own pip is not in the lock.
    let site = tree.join("Lib").join("site-packages");
    if site.is_dir() {
        fs::remove_dir_all(&site)?;
    }
    fs::create_dir_all(&site)?;
    let mut manifest = DocumentMut::new();
    manifest["name"] = value(project.name());
    manifest["platform"] = value(format!("{os}-{arch}"));
    manifest["python"] = value(&version);
    if let Some((_, build)) = python.split_once('+') {
        manifest["python-build"] = value(build);
    }

    // 2. Native packages, then the locked wheels over them.
    if native {
        let linked = crate::nativedeps::link_standalone(root, policy, &subdir, &tree)?;
        println!("{linked} native package(s) for {subdir}");
    }
    let env = crate::project::Project::load(root)?.standalone_env()?;
    let layout = crate::install::Layout {
        site,
        bin: tree.join("Scripts"),
        headers: tree.join("Include"),
        prefix: tree.clone(),
        python: "python".to_owned(),
        windows: true,
        shim_python: crate::install::PYTHON_ABOVE,
        replace: false,
    };
    crate::native::NativeBackend::new(policy).install_layout(
        project,
        &crate::python::triple_for(os, arch),
        &version,
        profile,
        &layout,
    )?;
    crate::licenses::check_site(
        &layout.site,
        policy.allow_licenses.as_deref(),
        &policy.license_exceptions,
    )?;

    for (name, text) in [
        ("vivar_native.py", startup_module(&env)),
        (STARTUP_FILE, STARTUP_LINE.to_owned()),
    ] {
        let file = layout.site.join(name);
        if file.exists() {
            bail!("a package ships {name}, which is this folder's own startup file");
        }
        fs::write(file, text)?;
    }
    // Where a package was installed from may be a private address.
    if let Ok(entries) = fs::read_dir(tree.join("Lib").join("site-packages")) {
        for entry in entries.flatten() {
            forget_origin(&entry.path())?;
        }
    }

    // 3. What no environment needs at run time.
    for dir in ["test", "ensurepip", "idlelib", "turtledemo"] {
        let _ = fs::remove_dir_all(tree.join("Lib").join(dir));
    }
    if let Ok(entries) = fs::read_dir(tree.join("tcl")) {
        for entry in entries.flatten() {
            let _ = fs::remove_dir_all(entry.path().join("demos"));
        }
    }

    // 4. Windows sees `lib` and `Lib` as one directory; so does the folder.
    fold_case(&tree)?;
    if !tree.join("python.exe").is_file() {
        bail!("the folder has no python.exe at its root");
    }

    // 5. What it was built from, by hash: the files themselves may name
    // private indexes and stay with whoever builds.
    manifest["lock-sha256"] = value(crate::sha256::file(&root.join("uv.lock"))?);
    if native {
        manifest["native-lock-sha256"] = value(crate::sha256::file(
            &root.join(crate::nativedeps::LOCKFILE),
        )?);
    }
    manifest["created-by"] = value(concat!("vivar ", env!("CARGO_PKG_VERSION")));
    fs::write(tree.join(STANDALONE), manifest.to_string())?;

    let mut files = Vec::new();
    walk(&tree, Path::new(""), &mut files)?;
    Ok((tree, version, files.len()))
}

/// Removes a distribution's `direct_url.json` and its line in RECORD.
fn forget_origin(dist_info: &Path) -> Result<()> {
    let file = dist_info.join("direct_url.json");
    if !dist_info.extension().is_some_and(|e| e == "dist-info") || !file.is_file() {
        return Ok(());
    }
    fs::remove_file(&file)?;
    let record = dist_info.join("RECORD");
    let text = fs::read_to_string(&record)?;
    let kept: String = text
        .lines()
        .filter(|l| !l.contains(".dist-info/direct_url.json,"))
        .map(|l| format!("{l}\n"))
        .collect();
    fs::write(record, kept)?;
    Ok(())
}

/// Merges entries of one directory whose names differ only by case, as the
/// Windows file system will. Two different files under one such name, or a
/// link (which a plain copy would lose), are errors.
fn fold_case(dir: &Path) -> Result<()> {
    let mut entries: Vec<PathBuf> = fs::read_dir(dir)?
        .map(|e| e.map(|e| e.path()))
        .collect::<std::io::Result<_>>()?;
    entries.sort();
    let mut seen: std::collections::BTreeMap<String, PathBuf> = Default::default();
    for path in entries {
        if path.is_symlink() {
            bail!(
                "{} is a link; a standalone folder holds plain files only",
                path.display()
            );
        }
        let name = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_lowercase();
        let Some(kept) = seen.get(&name) else {
            seen.insert(name, path);
            continue;
        };
        if path.is_dir() && kept.is_dir() {
            merge_dir(&path, kept)?;
        } else if path.is_file() && kept.is_file() && fs::read(&path)? == fs::read(kept)? {
            fs::remove_file(&path)?;
        } else {
            bail!(
                "{} and {} are one name on Windows",
                kept.display(),
                path.display()
            );
        }
    }
    for path in seen.values().filter(|p| p.is_dir()) {
        fold_case(path)?;
    }
    Ok(())
}

/// Moves what is in `from` into `to`; names that differ by case are left for
/// `fold_case`, which visits `to` next.
fn merge_dir(from: &Path, to: &Path) -> Result<()> {
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let dest = to.join(entry.file_name());
        if !dest.exists() {
            fs::rename(entry.path(), &dest)?;
        } else if entry.path().is_dir() && dest.is_dir() {
            merge_dir(&entry.path(), &dest)?;
        } else if fs::read(entry.path())? != fs::read(&dest)? {
            bail!(
                "{} and {} are one name on Windows",
                dest.display(),
                entry.path().display()
            );
        }
    }
    fs::remove_dir_all(from)?;
    Ok(())
}

/// A tar of `tree`, not compressed, with everything under the name of
/// `output`; made beside `tree`. With GNU tar the order, dates and owners are
/// fixed too, so equal folders give equal archives.
fn plain_tar(tree: &Path, output: &Path) -> Result<PathBuf> {
    let name = output.file_stem().context("the output has no name")?;
    let stage = tree.parent().context("the folder has no parent")?;
    let inner = stage.join("tar");
    fs::create_dir_all(&inner)?;
    fs::rename(tree, inner.join(name))?;
    let file = stage.join("out.tar");
    let mut tar = Command::new("tar");
    if cfg!(target_os = "linux") {
        tar.args([
            "--sort=name",
            "--mtime=@0",
            "--owner=0",
            "--group=0",
            "--numeric-owner",
        ]);
    }
    let status = tar
        .arg("-cf")
        .arg(&file)
        .arg("-C")
        .arg(&inner)
        .arg("--")
        .arg(name)
        .status()
        .context("failed to run `tar`")?;
    if !status.success() {
        bail!("tar failed");
    }
    Ok(file)
}

fn archive(tree: &Tree, name: &str, output: Option<&Path>, opts: PackOptions) -> Result<PathBuf> {
    let ext = if opts.zstd { "tar.zst" } else { "tar.gz" };
    let output = absolute(
        &output
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from(format!("{name}-{}.{ext}", tree.platform))),
    )?;
    let python_dir = &tree.python_dir;

    let mut manifest = DocumentMut::new();
    manifest["name"] = value(name);
    manifest["platform"] = value(&tree.platform);
    manifest["python"] = value(&tree.version);
    manifest["python-dir"] = value(python_dir);
    manifest["python-home"] = value(&tree.home);
    manifest["venv"] = value(&tree.venv);
    manifest["created-by"] = value(concat!("vivar ", env!("CARGO_PKG_VERSION")));
    manifest["created"] = value(crate::sbom::timestamp());
    if opts.host_cuda {
        manifest["host-cuda"] = value(true);
    }
    if python_dir.is_empty() {
        manifest["native"] = value(true);
    }

    let staging = std::env::temp_dir().join(format!("vivar-pack-{}", std::process::id()));
    fs::create_dir_all(&staging)?;
    fs::write(staging.join(MANIFEST), manifest.to_string())?;
    let mm = major_minor(&tree.version);
    let sums = checksums(&tree.root, &tree.python_root, python_dir, &mm, opts)?;
    fs::write(staging.join(CHECKSUMS), &sums)?;
    let manifest_bytes = manifest.to_string().into_bytes();
    let inv = inventory(
        &tree.root,
        &tree.python_root,
        python_dir,
        &mm,
        opts,
        &manifest_bytes,
    )?;
    fs::write(staging.join(INVENTORY), &inv)?;
    if opts.sign {
        let key = crate::sign::require_key()?;
        fs::write(
            staging.join(crate::sign::SIGNATURE),
            crate::sign::sign(sums.as_bytes(), inv.as_bytes(), &key),
        )?;
    }

    let mut tar = Command::new("tar");
    tar.arg("-c");
    if opts.zstd {
        tar.arg("--zstd");
    } else {
        tar.arg("-z");
    }
    tar.arg("-f").arg(&output);
    // A bundle is a frozen environment: no bytecode caches, tool caches, or the
    // runtime's own installer/IDE/test baggage. `lib/pythonX.Y` is the Unix
    // layout, `Lib` the Windows one.
    let junk = [
        "__pycache__",
        "*.pyc",
        "*.pyo",
        ".pytest_cache",
        ".mypy_cache",
        ".ruff_cache",
        ".hypothesis",
        ".venv/CACHEDIR.TAG",
        ".venv/.gitignore",
        ".venv/.lock",
    ];
    for pattern in junk {
        tar.arg(format!("--exclude={pattern}"));
    }
    // A native prefix is its own Python root, with site-packages kept.
    let py_root = if python_dir.is_empty() {
        ".venv"
    } else {
        python_dir
    };
    for stdlib in [format!("lib/python{mm}"), "Lib".to_owned()] {
        // test suite (~25 MB), pip/ensurepip (a uv venv never uses them), IDLE
        for dir in ["test", "site-packages", "ensurepip", "idlelib"] {
            if python_dir.is_empty() && dir == "site-packages" {
                continue;
            }
            tar.arg(format!("--exclude={py_root}/{stdlib}/{dir}"));
        }
    }
    for demos in ["lib/*/demos", "tcl/*/demos"] {
        tar.arg(format!("--exclude={py_root}/{demos}"));
    }
    if opts.slim && !python_dir.is_empty() {
        // The interpreter is statically linked; libpython only serves embedders.
        tar.arg(format!("--exclude={python_dir}/lib/libpython*"));
    }
    if opts.host_cuda {
        for sub in ["lib", "bin"] {
            tar.arg(format!("--exclude=site-packages/nvidia/*/{sub}"));
        }
    }
    tar.arg(format!("--exclude={py_root}/share/man"))
        .arg("-C")
        .arg(&staging)
        .arg(MANIFEST)
        .arg(CHECKSUMS)
        .arg(INVENTORY);
    if opts.sign {
        tar.arg(crate::sign::SIGNATURE);
    }
    tar.arg("-C").arg(&tree.root).arg(".venv");
    for file in [
        "pyproject.toml",
        "uv.lock",
        ".python-version",
        crate::nativedeps::LOCKFILE,
    ] {
        if tree.root.join(file).is_file() {
            tar.arg(file);
        }
    }
    if !python_dir.is_empty() {
        tar.arg("-C")
            .arg(tree.python_root.parent().unwrap_or(&tree.python_root))
            .arg(python_dir);
    }

    // GNU tar reports "file changed as we read it" when a file's ctime
    // moves while it is being read, which a hard link made by another
    // environment installing the same wheel does (store files are shared
    // inodes; their content is read-only). That is no change at all, so
    // the archive is simply made again.
    let mut attempts = 0;
    let out = loop {
        attempts += 1;
        let out = tar.output().context("failed to run `tar`")?;
        let stderr = String::from_utf8_lossy(&out.stderr);
        let only_links = !out.status.success()
            && attempts < 4
            && stderr.lines().filter(|l| !l.trim().is_empty()).all(|l| {
                l.contains("file changed as we read it")
                    || l.contains("Exiting with failure status")
            });
        if !only_links {
            break out;
        }
        // The same warning covers a real change; the checksum list and the
        // inventory already staged must still describe every file, or the
        // bundle would be a lie.
        let same = checksums(&tree.root, &tree.python_root, python_dir, &mm, opts)? == sums
            && inventory(
                &tree.root,
                &tree.python_root,
                python_dir,
                &mm,
                opts,
                &manifest_bytes,
            )? == inv;
        if !same {
            let _ = fs::remove_dir_all(&staging);
            bail!("files in the environment changed while it was being packed; run `vivar pack` again");
        }
    };
    let _ = fs::remove_dir_all(&staging);
    if !out.status.success() {
        eprint!("{}", String::from_utf8_lossy(&out.stderr));
        if opts.zstd {
            bail!("tar exited with status {} (is zstd installed? `vivar pack` without --zstd uses gzip)", out.status.code().unwrap_or(1));
        }
        bail!("tar exited with status {}", out.status.code().unwrap_or(1));
    }
    Ok(output)
}

/// Extracts a bundle into `dest` and points the venv at the Python that came
/// with it. Returns the absolute destination.
pub fn unpack(
    archive: &Path,
    dest: &Path,
    require_signature: bool,
    trust: &crate::sign::Trust,
    dedupe_with: Option<&Path>,
    not_before: Option<&str>,
) -> Result<PathBuf> {
    fs::create_dir_all(dest).with_context(|| format!("creating {}", dest.display()))?;
    let dest = absolute(dest)?;
    if dest.join(".venv").exists() {
        bail!(
            "{} already contains a .venv; unpack into an empty directory",
            dest.display()
        );
    }
    extract(archive, &dest)?;
    if !dest.join(MANIFEST).is_file() {
        bail!(
            "{} is not a vivar bundle (no {MANIFEST})",
            archive.display()
        );
    }
    check_signature(&dest, require_signature, trust)?;
    // A valid old bundle is still an old bundle: refuse one packed before
    // the date asked for (the stamp is under the signature).
    if let Some(floor) = not_before {
        let created = manifest_of(&dest)?
            .get("created")
            .and_then(|v| v.as_str())
            .map(str::to_owned)
            .unwrap_or_default();
        if created.is_empty() || created.as_str() < floor {
            bail!(
                "{} was packed {}, before {floor} (--not-before)",
                archive.display(),
                if created.is_empty() {
                    "at an unknown time".to_owned()
                } else {
                    format!("on {created}")
                }
            );
        }
    }
    let mut bad = verify_checksums(&dest)?;
    if dest.join(INVENTORY).is_file() {
        bad.extend(verify_inventory(&dest)?);
    }
    if !bad.is_empty() {
        bail!(
            "{} failed its integrity check; {} file(s) differ from when it was packed:\n  {}",
            archive.display(),
            bad.len(),
            bad.iter()
                .take(20)
                .cloned()
                .collect::<Vec<_>>()
                .join("\n  ")
        );
    }
    relocate(&dest)?;
    if let Some(other) = dedupe_with {
        let saved = dedupe(&dest, other)?;
        println!(
            "deduplicated {:.1} MB against {}",
            saved as f64 / 1e6,
            other.display()
        );
    }
    Ok(dest)
}

fn extract(archive: &Path, dest: &Path) -> Result<()> {
    let status = Command::new("tar")
        .arg("-xf")
        .arg(archive)
        .arg("-C")
        .arg(dest)
        .status()
        .context("failed to run `tar`")?;
    if !status.success() {
        bail!("tar exited with status {}", status.code().unwrap_or(1));
    }
    Ok(())
}

/// Verifies the signature when there is one or when one is required, against
/// the keys this machine trusts (policy, `VIVAR_TRUSTED_KEYS`, its own; only
/// the policy's under a locked one).
fn check_signature(dir: &Path, required: bool, trust: &crate::sign::Trust) -> Result<()> {
    let has_sig = dir.join(crate::sign::SIGNATURE).is_file();
    if !has_sig && !required {
        return Ok(());
    }
    if !has_sig {
        bail!("this bundle is not signed and policy (or --require-signature) demands it");
    }
    let trusted = crate::sign::trusted_keys(&trust.keys, trust.locked)?;
    crate::sign::verify(dir, &trusted)?;
    println!("signature verified with a trusted key");
    Ok(())
}

/// A member name from a checksum list or delta that is safe to join onto a
/// bundle directory: relative, no `..`, no absolute prefix.
fn safe_member(member: &str) -> bool {
    let p = Path::new(member);
    !member.is_empty()
        && p.is_relative()
        && !member.starts_with(['/', '\\'])
        && !member.contains(':')
        && p.components()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
}

fn manifest_of(dir: &Path) -> Result<DocumentMut> {
    fs::read_to_string(dir.join(MANIFEST))
        .with_context(|| format!("{} has no {MANIFEST}", dir.display()))?
        .parse()
        .context("parsing bundle manifest")
}

/// Points an extracted bundle's venv at its own Python: symlinks, text paths
/// and (Windows) launcher resources. Idempotent, so a delta can re-run it.
fn relocate(dest: &Path) -> Result<()> {
    let manifest = manifest_of(dest)?;
    let field = |key: &str| -> Result<String> {
        manifest
            .get(key)
            .and_then(|v| v.as_str())
            .map(str::to_owned)
            .ok_or_else(|| anyhow!("bundle manifest is missing `{key}`"))
    };
    let bundle_platform = field("platform")?;
    if bundle_platform != platform() {
        bail!(
            "bundle was packed on {bundle_platform} but this machine is {}",
            platform()
        );
    }

    let old_venv = field("venv")?;
    let old_home = field("python-home")?;
    let python_dir = field("python-dir")?;
    let new_venv = dest.join(".venv");
    let native = python_dir.is_empty();
    let new_root = if native {
        new_venv.clone()
    } else {
        dest.join(&python_dir)
    };
    let new_home = if cfg!(windows) {
        new_root.clone()
    } else {
        new_root.join("bin")
    };
    let bin = new_venv.join(VENV_BIN);
    // 0. A native prefix: every file that holds the old path, binaries kept
    // to length, before the text passes below.
    if native {
        let changed = crate::condalink::relocate(&new_venv, &old_venv.replace('\\', "/"))?;
        if changed > 0 {
            println!("relocated {changed} native file(s)");
        }
    }

    // 1. `python`, `python3`, … symlinks pointed at the old Python install (Unix).
    for entry in fs::read_dir(&bin)? {
        let path = entry?.path();
        if !path.is_symlink() {
            continue;
        }
        let target = fs::read_link(&path)?;
        if let Ok(rest) = target.strip_prefix(&old_home) {
            relink(&path, &new_home.join(rest))?;
        }
    }

    // 2. Shebangs, activate scripts, and pyvenv.cfg carry the old paths as text.
    let new_venv_s = new_venv.to_string_lossy().into_owned();
    let new_home_s = new_home.to_string_lossy().into_owned();
    let mut replacements = vec![
        (old_venv.clone(), new_venv_s.clone()),
        (old_home.clone(), new_home_s.clone()),
    ];
    if cfg!(windows) {
        // Some activate scripts spell Windows paths with forward slashes.
        replacements.push((old_venv.replace('\\', "/"), new_venv_s.replace('\\', "/")));
        replacements.push((old_home.replace('\\', "/"), new_home_s.replace('\\', "/")));
    }
    let mut files: Vec<PathBuf> = fs::read_dir(&bin)?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.is_file() && !p.is_symlink())
        .collect();
    files.push(new_venv.join("pyvenv.cfg"));
    for path in &files {
        rewrite(path, &replacements)?;
    }

    // 3. Windows launchers embed the interpreter path in a PE resource. A
    // native prefix uses CPython's own venv launchers, which read pyvenv.cfg.
    if cfg!(windows) && !native {
        patch_launchers(&bin, &old_venv, &old_home, &python_dir)?;
    }
    Ok(())
}

/// Parses a checksum list into `(member, sha256)` pairs.
fn parse_checksums(text: &str) -> Vec<(String, String)> {
    text.lines()
        .filter_map(|l| l.split_once("  "))
        .map(|(d, m)| (m.to_owned(), d.to_owned()))
        .collect()
}

/// Replaces files in `dest` that are byte-identical (per both checksum lists)
/// to files in `other` with hard links to them. Returns the bytes saved.
fn dedupe(dest: &Path, other: &Path) -> Result<u64> {
    let theirs: std::collections::HashMap<String, String> = parse_checksums(
        &fs::read_to_string(other.join(CHECKSUMS))
            .with_context(|| format!("{} is not an unpacked vivar bundle", other.display()))?,
    )
    .into_iter()
    .collect();
    let mut saved = 0;
    for (member, digest) in parse_checksums(&fs::read_to_string(dest.join(CHECKSUMS))?) {
        if theirs.get(&member) != Some(&digest) {
            continue;
        }
        let (mine, existing) = (dest.join(&member), other.join(&member));
        let (Ok(a), Ok(b)) = (fs::metadata(&mine), fs::metadata(&existing)) else {
            continue;
        };
        if !a.is_file() || !b.is_file() || a.len() != b.len() || !safe_member(&member) {
            continue;
        }
        // The other bundle's list says what the file was; check what it is.
        if crate::sha256::file(&existing).ok().as_deref() != Some(digest.as_str()) {
            continue;
        }
        let tmp = mine.with_extension("vivar-dedupe");
        if fs::hard_link(&existing, &tmp).is_err() {
            // Different filesystem or no hard-link support: stop quietly.
            let _ = fs::remove_file(&tmp);
            break;
        }
        fs::rename(&tmp, &mine)?;
        saved += a.len();
    }
    Ok(saved)
}

const DELTA: &str = "vivar-delta.toml";

/// `vivar diff --patch old new -o delta`: an archive holding what changed
/// between two bundles of the same environment line, plus the new manifest and
/// checksums. `unpack --apply` turns an unpacked `old` into `new`.
pub fn make_delta(old: &Path, new: &Path, output: &Path) -> Result<String> {
    let tmp = std::env::temp_dir().join(format!("vivar-delta-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    let result = (|| {
        let (old_dir, new_dir, stage) = (tmp.join("old"), tmp.join("new"), tmp.join("stage"));
        for d in [&old_dir, &new_dir, &stage] {
            fs::create_dir_all(d)?;
        }
        // Only the checksum lists of the old bundle are needed; everything of the new one.
        let status = Command::new("tar")
            .arg("-xf")
            .arg(old)
            .arg("-C")
            .arg(&old_dir)
            .args([MANIFEST, CHECKSUMS])
            .status()
            .context("failed to run `tar`")?;
        if !status.success() {
            bail!("{} is not a vivar bundle", old.display());
        }
        // Older bundles have no inventory; a missing one just means "all differ".
        let _ = Command::new("tar")
            .arg("-xf")
            .arg(old)
            .arg("-C")
            .arg(&old_dir)
            .arg(INVENTORY)
            .output();
        extract(new, &new_dir)?;
        let old_m = manifest_of(&old_dir)?;
        let new_m = manifest_of(&new_dir)?;
        for key in ["platform", "python-dir"] {
            let (a, b) = (
                old_m.get(key).and_then(|v| v.as_str()),
                new_m.get(key).and_then(|v| v.as_str()),
            );
            if key == "platform" && a != b {
                bail!("bundles are for different platforms ({:?} vs {:?})", a, b);
            }
        }
        let old_sums = fs::read(old_dir.join(CHECKSUMS))?;
        let old_inv = fs::read_to_string(old_dir.join(INVENTORY)).unwrap_or_default();
        let new_inv = fs::read_to_string(new_dir.join(INVENTORY))?;
        // Both lists together are the complete member inventory, symlinks included.
        let strip = |m: String| m.strip_prefix("link:").map(str::to_owned).unwrap_or(m);
        let old_list: std::collections::HashMap<String, String> =
            parse_checksums(&String::from_utf8_lossy(&old_sums))
                .into_iter()
                .chain(parse_checksums(&old_inv))
                .map(|(m, d)| (strip(m), d))
                .collect();
        let new_list: Vec<(String, String)> =
            parse_checksums(&fs::read_to_string(new_dir.join(CHECKSUMS))?)
                .into_iter()
                .chain(parse_checksums(&new_inv))
                .map(|(m, d)| (strip(m), d))
                .collect();

        let mut changed = Vec::new();
        for (member, digest) in &new_list {
            if member != MANIFEST && old_list.get(member) != Some(digest) {
                changed.push(member.clone());
            }
        }
        let new_names: std::collections::HashSet<&String> =
            new_list.iter().map(|(m, _)| m).collect();
        let removed: Vec<&String> = old_list
            .keys()
            .filter(|m| !new_names.contains(m) && *m != MANIFEST && safe_member(m))
            .collect();

        // Everything in the inventory always travels: launchers, activate scripts,
        // pyvenv.cfg and symlinks are small, get rewritten by relocation, and
        // this way the whole executable surface is replaced and verified.
        let always: Vec<String> = parse_checksums(&new_inv)
            .into_iter()
            .map(|(m, _)| strip(m))
            .filter(|m| m != MANIFEST && !changed.contains(m))
            .collect();
        for member in changed.iter().chain(always.iter()) {
            let (from, to) = (new_dir.join(member), stage.join(member));
            let Ok(meta) = fs::symlink_metadata(&from) else {
                continue;
            };
            fs::create_dir_all(to.parent().context("member has no parent")?)?;
            if meta.is_symlink() {
                #[cfg(unix)]
                std::os::unix::fs::symlink(fs::read_link(&from)?, &to)?;
            } else {
                fs::copy(&from, &to)?;
            }
        }
        fs::copy(new_dir.join(MANIFEST), stage.join(MANIFEST))?;
        fs::copy(new_dir.join(CHECKSUMS), stage.join(CHECKSUMS))?;
        fs::copy(new_dir.join(INVENTORY), stage.join(INVENTORY))?;
        if new_dir.join(crate::sign::SIGNATURE).is_file() {
            fs::copy(
                new_dir.join(crate::sign::SIGNATURE),
                stage.join(crate::sign::SIGNATURE),
            )?;
        }
        let mut delta = DocumentMut::new();
        delta["base-checksums"] = value(crate::sha256::hex(&{
            let mut h = crate::sha256::Sha256::new();
            h.update(&old_sums);
            h.finish()
        }));
        let mut removed_arr = toml_edit::Array::new();
        for r in &removed {
            removed_arr.push(r.as_str());
        }
        delta["removed"] = value(removed_arr);
        delta["created-by"] = value(concat!("vivar ", env!("CARGO_PKG_VERSION")));
        fs::write(stage.join(DELTA), delta.to_string())?;

        let output = absolute(output)?;
        let status = Command::new("tar")
            .arg("-czf")
            .arg(&output)
            .arg("-C")
            .arg(&stage)
            .arg(".")
            .status()
            .context("failed to run `tar`")?;
        if !status.success() {
            bail!("tar exited with status {}", status.code().unwrap_or(1));
        }
        let size = fs::metadata(&output).map(|m| m.len()).unwrap_or(0);
        Ok(format!(
            "{} changed, {} removed; delta {} ({:.1} MB)",
            changed.len(),
            removed.len(),
            output.display(),
            size as f64 / 1e6
        ))
    })();
    let _ = fs::remove_dir_all(&tmp);
    result
}

/// `vivar unpack --apply delta dir`: brings an unpacked bundle up to the new
/// one. The directory must still match the delta's base checksum list.
pub fn apply_delta(
    delta: &Path,
    dir: &Path,
    require_signature: bool,
    trust: &crate::sign::Trust,
) -> Result<()> {
    let dir = absolute(dir)?;
    if !dir.join(CHECKSUMS).is_file() {
        bail!("{} is not an unpacked vivar bundle", dir.display());
    }
    let tmp = std::env::temp_dir().join(format!("vivar-apply-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp)?;
    let result = (|| {
        extract(delta, &tmp)?;
        let meta: DocumentMut = fs::read_to_string(tmp.join(DELTA))
            .with_context(|| format!("{} is not a vivar delta", delta.display()))?
            .parse()?;
        let base = meta
            .get("base-checksums")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let current = crate::sha256::file(&dir.join(CHECKSUMS))?;
        if base != current {
            bail!(
                "this delta was made against a different bundle than the one in {}",
                dir.display()
            );
        }
        // The base must be intact before anything is touched, or a failed update
        // could never be retried.
        let damaged = verify_checksums(&dir)?;
        if !damaged.is_empty() {
            bail!(
                "{} no longer matches the bundle it was unpacked from ({} file(s)); re-unpack it before applying a delta",
                dir.display(),
                damaged.len()
            );
        }
        check_signature(&tmp, require_signature, trust)?;
        // Only members the base actually had can be removed, and only inside it.
        let base_members: std::collections::HashSet<String> =
            parse_checksums(&fs::read_to_string(dir.join(CHECKSUMS))?)
                .into_iter()
                .chain(parse_checksums(
                    &fs::read_to_string(dir.join(INVENTORY)).unwrap_or_default(),
                ))
                .map(|(m, _)| m.strip_prefix("link:").map(str::to_owned).unwrap_or(m))
                .collect();
        let removed: Vec<String> = meta
            .get("removed")
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str())
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        for member in &removed {
            if !safe_member(member) || !base_members.contains(member) {
                bail!("delta asks to remove {member:?}, which is not part of the bundle; refusing");
            }
        }
        for member in &removed {
            let _ = fs::remove_file(dir.join(member));
        }
        // Copy the delta's files over; the old bundle's relocated files are replaced.
        copy_tree(&tmp, &dir)?;
        let _ = fs::remove_file(dir.join(DELTA));
        if !tmp.join(crate::sign::SIGNATURE).is_file() {
            let _ = fs::remove_file(dir.join(crate::sign::SIGNATURE));
        }
        let mut bad = verify_checksums(&dir)?;
        // Every inventory member travelled in the delta and was just copied in,
        // so the destination is checked against the new inventory before relocation.
        bad.extend(verify_inventory(&dir)?);
        if !bad.is_empty() {
            bail!(
                "the updated bundle fails its integrity check ({} file(s)):\n  {}",
                bad.len(),
                bad.iter()
                    .take(20)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join("\n  ")
            );
        }
        relocate(&dir)?;
        println!(
            "applied {} to {}: {} file(s) removed",
            delta.display(),
            dir.display(),
            removed.len()
        );
        Ok(())
    })();
    let _ = fs::remove_dir_all(&tmp);
    result
}

fn copy_tree(from: &Path, to: &Path) -> Result<()> {
    for entry in fs::read_dir(from)?.flatten() {
        let (src, dst) = (entry.path(), to.join(entry.file_name()));
        let meta = fs::symlink_metadata(&src)?;
        if meta.is_dir() {
            fs::create_dir_all(&dst)?;
            copy_tree(&src, &dst)?;
        } else if meta.is_symlink() {
            let _ = fs::remove_file(&dst);
            #[cfg(unix)]
            std::os::unix::fs::symlink(fs::read_link(&src)?, &dst)?;
            #[cfg(windows)]
            fs::copy(&src, &dst)?;
        } else {
            let _ = fs::remove_file(&dst);
            fs::copy(&src, &dst)?;
        }
    }
    Ok(())
}

fn major_minor(version: &str) -> String {
    version.splitn(3, '.').take(2).collect::<Vec<_>>().join(".")
}

fn relink(link: &Path, target: &Path) -> Result<()> {
    fs::remove_file(link)?;
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link)
            .with_context(|| format!("linking {} -> {}", link.display(), target.display()))
    }
    #[cfg(not(unix))]
    {
        let _ = target;
        bail!(
            "unexpected symlink {} in a Windows environment",
            link.display()
        )
    }
}

/// Replaces every occurrence of each old string in a text file.
/// Binaries (anything with a NUL in the first KiB) are left alone.
fn rewrite(path: &Path, replacements: &[(String, String)]) -> Result<()> {
    let original = fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    if original.iter().take(1024).any(|&b| b == 0) {
        return Ok(());
    }
    let mut data = original.clone();
    for (old, new) in replacements {
        data = replace_bytes(&data, old.as_bytes(), new.as_bytes());
    }
    if data != original {
        fs::write(path, data).with_context(|| format!("rewriting {}", path.display()))?;
    }
    Ok(())
}

fn replace_bytes(data: &[u8], old: &[u8], new: &[u8]) -> Vec<u8> {
    if old.is_empty() {
        return data.to_vec();
    }
    let mut out = Vec::with_capacity(data.len());
    let mut i = 0;
    while i < data.len() {
        if data[i..].starts_with(old) {
            out.extend_from_slice(new);
            i += old.len();
        } else {
            out.push(data[i]);
            i += 1;
        }
    }
    out
}

/// uv's Windows launchers (`python.exe`, `pythonw.exe`, and every console
/// script) store the interpreter path in a PE resource (`UV_PYTHON_PATH`)
/// whose length lives in the resource table. A *relative* path is resolved
/// next to the launcher, so writing a short relative one in place makes the
/// launchers location-independent for good.
fn patch_launchers(bin: &Path, old_venv: &str, old_home: &str, python_dir: &str) -> Result<()> {
    for entry in fs::read_dir(bin)? {
        let path = entry?.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.ends_with(".exe") {
            continue;
        }
        let candidates: Vec<(String, String)> = if name == "python.exe" || name == "pythonw.exe" {
            vec![(
                format!("{old_home}\\{name}"),
                format!("..\\..\\{python_dir}\\{name}"),
            )]
        } else {
            ["python.exe", "pythonw.exe"]
                .iter()
                .map(|py| (format!("{old_venv}\\Scripts\\{py}"), (*py).to_owned()))
                .collect()
        };
        for (old, new) in candidates {
            if patch_launcher(&path, old.as_bytes(), &new)? {
                break;
            }
        }
    }
    Ok(())
}

/// Returns `false` when the file doesn't contain `old` (not a uv launcher we know).
fn patch_launcher(exe: &Path, old: &[u8], new: &str) -> Result<bool> {
    let mut data = fs::read(exe)?;
    if new.len() > old.len() {
        bail!(
            "{}: launcher path {new} is longer than the original; unpack into a shorter directory",
            exe.display()
        );
    }
    // The path can occur more than once (the embedded script's shebang holds a
    // copy); only the occurrence backed by a resource entry is the launcher's
    // interpreter path. Skipping the others keeps a second relocation harmless.
    let mut from = 0;
    while let Some(rel) = find(&data[from..], old) {
        let off = from + rel;
        let Some(rva) = rva_of(&data, off) else {
            bail!("{} is not a PE file vivar understands", exe.display());
        };
        let mut entry_key = rva.to_le_bytes().to_vec();
        entry_key.extend_from_slice(&(old.len() as u32).to_le_bytes());
        if let Some(entry) = find(&data, &entry_key) {
            data[entry + 4..entry + 8].copy_from_slice(&(new.len() as u32).to_le_bytes());
            data[off..off + old.len()].fill(0);
            data[off..off + new.len()].copy_from_slice(new.as_bytes());
            fs::write(exe, data).with_context(|| format!("rewriting {}", exe.display()))?;
            return Ok(true);
        }
        from = off + 1;
    }
    Ok(false)
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    (!needle.is_empty())
        .then(|| hay.windows(needle.len()).position(|w| w == needle))
        .flatten()
}

fn u16le(d: &[u8], at: usize) -> Option<u16> {
    d.get(at..at + 2).map(|b| u16::from_le_bytes([b[0], b[1]]))
}

fn u32le(d: &[u8], at: usize) -> Option<u32> {
    d.get(at..at + 4)
        .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

/// Maps a file offset to a relative virtual address via the PE section table.
fn rva_of(pe: &[u8], off: usize) -> Option<u32> {
    let e_lfanew = u32le(pe, 0x3c)? as usize;
    if pe.get(e_lfanew..e_lfanew + 4)? != b"PE\0\0" {
        return None;
    }
    let sections = u16le(pe, e_lfanew + 6)? as usize;
    let optional = u16le(pe, e_lfanew + 20)? as usize;
    let table = e_lfanew + 24 + optional;
    (0..sections).find_map(|i| {
        let s = table + i * 40;
        let vaddr = u32le(pe, s + 12)? as usize;
        let raw_size = u32le(pe, s + 16)? as usize;
        let raw_ptr = u32le(pe, s + 20)? as usize;
        (off >= raw_ptr && off < raw_ptr + raw_size).then(|| (vaddr + off - raw_ptr) as u32)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replaces_all_occurrences() {
        assert_eq!(replace_bytes(b"a/x/b/x", b"/x", b"/yy"), b"a/yy/b/yy");
        assert_eq!(replace_bytes(b"nothing", b"zzz", b"y"), b"nothing");
        assert_eq!(replace_bytes(b"abc", b"", b"y"), b"abc");
    }

    #[test]
    fn extension_names_are_checked_against_the_platform() {
        let ok = |n: &str, os: &str, arch: &str| extension_mismatch(n, os, arch, "3.12").is_none();
        assert!(ok("x.cpython-312-x86_64-linux-gnu.so", "linux", "x86_64"));
        assert!(ok("x.cpython-312-darwin.so", "macos", "aarch64"));
        assert!(ok("x.cp312-win_amd64.pyd", "windows", "x86_64"));
        assert!(ok("x.abi3.so", "linux", "aarch64"));
        assert!(ok("libfoo.so", "linux", "aarch64"));
        assert!(ok("readme.txt", "windows", "x86_64"));
        assert!(!ok("x.cpython-311-x86_64-linux-gnu.so", "linux", "x86_64"));
        assert!(!ok("x.cpython-312-aarch64-linux-gnu.so", "linux", "x86_64"));
        assert!(!ok(
            "x.cpython-312-x86_64-linux-gnu.so",
            "windows",
            "x86_64"
        ));
        assert!(!ok("x.cp312-win_amd64.pyd", "linux", "x86_64"));
        assert!(!ok("x.cp312-win_arm64.pyd", "windows", "x86_64"));
        assert!(!ok("x.cp313-win_amd64.pyd", "windows", "x86_64"));
    }

    #[test]
    fn major_minor_from_version_info() {
        assert_eq!(major_minor("3.12.12"), "3.12");
        assert_eq!(major_minor("3.13"), "3.13");
    }

    #[test]
    fn strips_windows_verbatim_prefix() {
        assert_eq!(
            strip_verbatim(PathBuf::from(r"\\?\C:\x")),
            PathBuf::from(r"C:\x")
        );
        assert_eq!(
            strip_verbatim(PathBuf::from(r"\\?\UNC\srv\s")),
            PathBuf::from(r"\\?\UNC\srv\s")
        );
        assert_eq!(strip_verbatim(PathBuf::from("/x")), PathBuf::from("/x"));
    }

    /// A minimal PE: one section mapped file 0x200.. to RVA 0x1000, holding a
    /// resource data entry followed by the path it describes.
    fn fake_launcher(path: &[u8]) -> Vec<u8> {
        let mut pe = vec![0u8; 0x400];
        pe[0x3c..0x40].copy_from_slice(&0x40u32.to_le_bytes());
        pe[0x40..0x44].copy_from_slice(b"PE\0\0");
        pe[0x46..0x48].copy_from_slice(&1u16.to_le_bytes()); // sections
        pe[0x54..0x56].copy_from_slice(&0u16.to_le_bytes()); // optional header size
        let s = 0x40 + 24;
        pe[s + 12..s + 16].copy_from_slice(&0x1000u32.to_le_bytes());
        pe[s + 16..s + 20].copy_from_slice(&0x200u32.to_le_bytes());
        pe[s + 20..s + 24].copy_from_slice(&0x200u32.to_le_bytes());
        let path_off = 0x210;
        let entry = 0x200;
        pe[entry..entry + 4].copy_from_slice(&(0x1000 + (path_off - 0x200) as u32).to_le_bytes());
        pe[entry + 4..entry + 8].copy_from_slice(&(path.len() as u32).to_le_bytes());
        pe[path_off..path_off + path.len()].copy_from_slice(path);
        pe
    }

    #[test]
    fn patches_launcher_path_and_resource_size_in_place() {
        let dir = std::env::temp_dir().join(format!("vivar-launcher-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("tool.exe");
        let old = br"C:\old\.venv\Scripts\python.exe";
        fs::write(&exe, fake_launcher(old)).unwrap();

        assert!(patch_launcher(&exe, old, "python.exe").unwrap());
        let data = fs::read(&exe).unwrap();
        assert_eq!(u32le(&data, 0x204), Some(10));
        assert_eq!(&data[0x210..0x21a], b"python.exe");
        assert!(data[0x21a..0x210 + old.len()].iter().all(|&b| b == 0));

        assert!(!patch_launcher(&exe, b"not there", "x").unwrap());
        assert!(patch_launcher(&exe, b"python.exe", "a-much-longer-path").is_err());
        fs::remove_dir_all(&dir).unwrap();
    }
}
