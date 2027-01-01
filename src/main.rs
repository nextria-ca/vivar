mod audit;
mod backend;
mod bundle;
mod bzip2;
mod condaindex;
mod condalink;
mod condasolve;
mod condaspec;
mod dirs;
mod doctor;
mod ed25519;
mod envs;
mod export;
mod gpu;
mod import;
mod index;
mod install;
mod json;
mod kernel;
mod licenses;
mod lock;
mod man;
mod msgpack;
mod native;
mod nativedeps;
mod pep;
mod project;
mod publish;
mod python;
mod resolve;
mod sbom;
mod sha256;
mod sha512;
mod sign;
mod skill;
mod tar;
mod tool;
mod upgrade;
mod venv;
mod verify;
mod wheelhouse;
mod zip;
mod zstd;

use anyhow::{bail, Result};
use backend::{Backend, UvBackend};
use clap::{CommandFactory, Parser, Subcommand};
use native::NativeBackend;
use project::Project;
use std::path::PathBuf;

#[derive(Parser)]
#[command(
    name = "vivar",
    version,
    about = "Fast, license-safe Python environment manager"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Create a new project in the current directory
    #[command(
        long_about = "Create a new project in the current directory: a PEP 621 pyproject.toml, a \
.python-version pin, vivar's defaults, and (unless --no-sync) a .venv on the chosen Python \
with a lockfile when uv is available. --template picks a shape: app (default), library \
(build backend and src/ layout), service (library plus a `serve` task and entry point), \
or notebook (ipykernel, jupyterlab, notebooks/ and a `lab` task). The result is a plain \
Python project that uv and pip understand without vivar."
    )]
    Init {
        /// Project name (defaults to the directory name)
        name: Option<String>,
        /// Python version to use, e.g. 3.12
        #[arg(long)]
        python: Option<String>,
        /// Only write project files; don't create .venv or the lockfile yet
        #[arg(long)]
        no_sync: bool,
        /// A library: adds a build backend and a src/<package>/ layout (same as --template library)
        #[arg(long)]
        lib: bool,
        /// Project shape: app (default), library, service (library + `vivar run serve`), notebook (ipykernel + jupyterlab, notebooks/)
        #[arg(long, value_parser = ["app", "library", "service", "notebook"])]
        template: Option<String>,
    },
    /// Add dependencies to the project (checked against policy first)
    #[command(
        long_about = "Add dependencies to pyproject.toml, re-resolve the lockfile and sync the \
environment, as one transaction: a package the policy denies, a licence outside the \
allowlist or a failed install rolls pyproject.toml, uv.lock and the environment back. \
Resolution uses uv when it is on PATH and vivar's own resolver otherwise (VIVAR_BACKEND=native \
forces it). For torch, --cuda picks the PyTorch index for a CUDA or ROCm variant, or `auto` \
for whatever this machine's driver supports."
    )]
    Add {
        /// Requirements (`numpy`, `pandas>=2`, `pkg @ git+https://…`), or local
        /// wheels, archives and project directories (added as `path` sources)
        #[arg(required = true)]
        packages: Vec<String>,
        /// Add to a dependency group, e.g. dev
        #[arg(long)]
        group: Option<String>,
        /// Install a local project directory editable
        #[arg(short, long)]
        editable: bool,
        /// Native (conda-forge) packages: `gdal`, `cuda-toolkit 12.*`; the environment
        /// becomes a conda prefix with its own Python, PyPI packages install into it
        #[arg(long)]
        native: bool,
        /// PyTorch build for torch/torchvision/torchaudio: a CUDA version (12.4),
        /// `cpu`, `rocm6.2`, `auto` (match this machine's GPU; the default) or `none` (PyPI as is)
        #[arg(long)]
        cuda: Option<String>,
    },
    /// Create or extend a project from requirements.txt, a conda environment.yml,
    /// a Pipfile or a poetry pyproject.toml
    Import {
        file: PathBuf,
        /// Python version for a new project (default: what the file pins, else newest installed)
        #[arg(long)]
        python: Option<String>,
    },
    /// Everything CI wants in one go: declared deps vs policy, lock freshness,
    /// hashes, licenses, vulnerabilities and a verify run
    #[command(
        long_about = "One command for CI: every declared dependency against the policy (deny list, \
licence allowlist, hash and wheels-only requirements), the lockfile against pyproject.toml, \
the OSV vulnerability database against the locked versions, and a `verify` run of the \
environment. Exit status is non-zero on any failure; --json prints the findings."
    )]
    Check {
        /// Skip the OSV vulnerability query (offline machines)
        #[arg(long)]
        no_audit: bool,
        /// Skip the import/native-library verification
        #[arg(long)]
        no_verify: bool,
        #[arg(long)]
        json: bool,
    },
    /// Manage the key that signs bundles
    Key {
        #[command(subcommand)]
        command: KeyCommand,
    },
    /// Open an interactive shell with the project environment activated
    Shell {
        /// Also load KEY=VALUE pairs from this file
        #[arg(long)]
        env_file: Option<PathBuf>,
    },
    /// Machine variants of the project (cpu, cu124, rocm6.2 …) that share one lockfile
    Profile {
        #[command(subcommand)]
        command: ProfileCommand,
    },
    /// Register the project environment as a Jupyter kernel
    Kernel {
        #[command(subcommand)]
        command: KernelCommand,
    },
    /// Show the effective policy and where each rule comes from
    Policy {
        #[arg(long)]
        json: bool,
    },
    /// Remove dependencies from the project
    Remove {
        #[arg(required = true)]
        packages: Vec<String>,
        /// Native (conda-forge) packages declared with `add --native`
        #[arg(long)]
        native: bool,
    },
    /// Resolve dependencies and write the lockfile
    Lock,
    /// Make the environment match the lockfile exactly
    #[command(
        long_about = "Install exactly what uv.lock pins into .venv and remove anything else, \
hash-checking every wheel. Without uv on PATH vivar's own installer does this from the \
lock alone, offline when the wheels are cached or a wheelhouse is configured. --profile \
installs one machine variant (cpu, cu124, rocm6.2 ...); `auto` picks the one matching the \
GPU vivar detects."
    )]
    Sync {
        /// Install this profile's packages (`auto` picks the one for this machine's GPU)
        #[arg(long)]
        profile: Option<String>,
        /// Also install an extra of the project (repeatable)
        #[arg(long)]
        extra: Vec<String>,
    },
    /// Run a command, a `[tool.vivar.scripts]` task, or a PEP 723 script in the
    /// project environment (no activation needed)
    Run {
        /// Also load KEY=VALUE pairs from this file (API keys and the like)
        #[arg(long)]
        env_file: Option<PathBuf>,
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Show which locked packages have newer versions available
    Outdated {
        #[arg(long)]
        json: bool,
    },
    /// Upgrade locked packages (all, or the ones given) within the declared constraints
    UpgradeDeps { packages: Vec<String> },
    /// Show the dependency tree from the lockfile
    Tree {
        /// Maximum depth to show
        #[arg(long, default_value = "10")]
        depth: usize,
        #[arg(long)]
        json: bool,
    },
    /// Explain which dependencies pull a package in
    Why {
        package: String,
        #[arg(long)]
        json: bool,
    },
    /// List every installed package with its license
    Licenses {
        #[arg(long)]
        json: bool,
    },
    /// Check locked packages against the OSV vulnerability database
    Audit {
        #[arg(long)]
        json: bool,
    },
    /// Build the project's sdist and wheel into dist/
    Build,
    /// Upload the built distributions in dist/ to a package index
    #[command(
        long_about = "Upload wheels and source distributions to a package index through the \
upload API every index speaks (PyPI, devpi, Artifactory, Nexus, GitLab). Files default to \
everything in dist/. Credentials come from --token or --username/--password, from \
VIVAR_PUBLISH_TOKEN or VIVAR_PUBLISH_USERNAME/VIVAR_PUBLISH_PASSWORD, or from ~/.netrc; \
they are never put on a command line. --dry-run shows what would be sent."
    )]
    Publish {
        /// Files to upload (default: dist/*.whl and dist/*.tar.gz)
        files: Vec<PathBuf>,
        /// Upload endpoint (default: VIVAR_PUBLISH_URL or PyPI)
        #[arg(long)]
        repository_url: Option<String>,
        /// An API token (user `__token__`)
        #[arg(long, conflicts_with = "password")]
        token: Option<String>,
        #[arg(long)]
        username: Option<String>,
        #[arg(long)]
        password: Option<String>,
        /// Treat a file the index already has as uploaded
        #[arg(long)]
        skip_existing: bool,
        /// Show what would be uploaded and stop
        #[arg(long)]
        dry_run: bool,
    },
    /// Write deployment files for the locked environment
    Export {
        #[command(subcommand)]
        command: ExportCommand,
    },
    /// Show what changed between two bundles (archives or directories)
    Diff {
        a: PathBuf,
        b: PathBuf,
        /// Write a delta archive that turns an unpacked `a` into `b` (`vivar unpack --apply`)
        #[arg(long)]
        patch: bool,
        /// Delta file (default: <b>.delta.tar.gz)
        #[arg(short, long)]
        output: Option<PathBuf>,
    },
    /// Run and install command-line tools in their own environments
    Tool {
        #[command(subcommand)]
        command: ToolCommand,
    },
    /// Check this machine's vivar setup and the current project
    Doctor,
    /// Show environments and caches vivar manages and their sizes
    Env {
        #[command(subcommand)]
        command: EnvCommand,
    },
    /// Remove script environments and the package cache
    Clean {
        /// Also remove installed tool environments
        #[arg(long)]
        tools: bool,
        /// Remove the whole unpacked-wheel store, not only the wheels no
        /// environment links any more (environments keep their files)
        #[arg(long)]
        store: bool,
    },
    /// Print a shell completion script (bash, zsh, fish, powershell, elvish)
    Completions { shell: clap_complete::Shell },
    /// Write man pages (vivar.1 and one per subcommand) into a directory
    Man { dir: PathBuf },
    /// The vivar skill for coding agents (Claude Code, Codex): install or print it
    #[command(
        long_about = "A SKILL.md that teaches Claude Code and Codex how to drive vivar. `vivar skill \
install` puts it where both agents look (~/.claude/skills/vivar and $CODEX_HOME/skills/vivar, \
default ~/.codex/skills/vivar); `--project` installs it into the current project instead \
(.claude/skills/vivar and .agents/skills/vivar), where it ships with the repository."
    )]
    Skill {
        #[command(subcommand)]
        command: SkillCommand,
    },
    /// Archive the synced environment plus its Python for another machine
    #[command(
        long_about = "Archive the synced .venv, its standalone Python, pyproject.toml, uv.lock and \
.python-version into one tar.gz that unpacks anywhere with the same OS and CPU: no uv, no \
network, no Python required there. Everything a frozen environment never uses is left \
out (bytecode and tool caches, the runtime's tests, pip, IDLE). Every file is listed with \
its SHA-256 and `unpack` refuses an archive that does not match. --sign adds an Ed25519 \
signature over that list; --target builds for another platform from the lockfile; --slim, \
--use-host-cuda and --zstd trade size and speed."
    )]
    Pack {
        /// Output file (default: <name>-<os>-<arch>.tar.gz in the current directory)
        #[arg(short, long)]
        output: Option<PathBuf>,
        /// Leave out libpython (only embedders need it; saves ~30 MB)
        #[arg(long)]
        slim: bool,
        /// Build for another machine: <os>-<arch>, e.g. linux-x86_64 or macos-aarch64
        #[arg(long)]
        target: Option<String>,
        /// Python series for a --target bundle (default: the project's pin)
        #[arg(long)]
        python: Option<String>,
        /// Compress with zstd (much faster on multi-GB environments; needs zstd on the machine that unpacks)
        #[arg(long)]
        zstd: bool,
        /// Leave out the NVIDIA libraries from nvidia-* wheels; the target machine provides CUDA
        #[arg(long)]
        use_host_cuda: bool,
        /// Profile to bundle (default: the one .venv was last synced with)
        #[arg(long)]
        profile: Option<String>,
        /// Authenticate the bundle with the bundle key (`vivar key generate`)
        #[arg(long)]
        sign: bool,
        /// Make one folder (or an uncompressed .tar of it) that runs where it is copied to:
        /// Python at its root, packages inside, no `vivar unpack`. Windows targets only
        #[arg(long, requires = "target", conflicts_with_all = ["slim", "zstd", "use_host_cuda", "sign"])]
        standalone: bool,
    },
    /// Extract a bundle made by `vivar pack` and make it activatable here
    #[command(
        long_about = "Extract a bundle made by `vivar pack`, check every file against the bundle's \
checksum list (and its signature when there is one or when policy requires it), and \
rewrite the environment's paths, launchers and activate scripts for this location. \
--apply takes a delta from `vivar diff --patch` and upgrades an unpacked bundle in place; \
--dedupe-with hard-links files identical to another unpacked bundle."
    )]
    Unpack {
        archive: PathBuf,
        /// Directory to unpack into (default: the archive name without .tar.gz)
        dest: Option<PathBuf>,
        /// `archive` is a delta from `vivar diff --patch`; update the unpacked bundle in `dest`
        #[arg(long)]
        apply: bool,
        /// Refuse a bundle that isn't signed with the bundle key
        #[arg(long)]
        require_signature: bool,
        /// Hard-link files identical to this already-unpacked bundle (same filesystem)
        #[arg(long)]
        dedupe_with: Option<PathBuf>,
        /// Refuse a bundle packed before this date (`2026-10-30`, or a full timestamp):
        /// a valid signature on an old bundle is not a reason to install it
        #[arg(long, value_name = "DATE")]
        not_before: Option<String>,
    },
    /// Check every installed package imports and its native libraries, CUDA
    /// driver, and scripts work on this machine
    #[command(
        long_about = "Run the environment's own Python over every installed package: import each \
top-level module, load every native extension and name the shared libraries it cannot \
find, check that CUDA or ROCm packages have a driver that supports them, run a tensor on \
the GPU when torch is present, and confirm console scripts point at this environment. On \
an unpacked bundle it also reports files changed since packing. --json prints a report \
CI can gate on."
    )]
    Verify {
        /// Project, bundle archive or directory, or .venv (default: the current project)
        path: Option<PathBuf>,
        /// Report a missing GPU/driver as a warning instead of an error
        #[arg(long)]
        allow_missing_gpu: bool,
        /// Also list the packages that passed
        #[arg(short, long)]
        verbose: bool,
        /// Machine-readable report
        #[arg(long)]
        json: bool,
        /// Check the bundle's files, tags and layout without running it (automatic for
        /// an archive or a bundle built for another platform)
        #[arg(long = "static")]
        static_only: bool,
        /// Fail unless the GPU has at least this much memory, in GB (a model that needs
        /// 48 GB does not run on 24, however well the tensor probe went)
        #[arg(long, value_name = "GB")]
        min_vram: Option<f64>,
    },
    /// Replace this binary with the latest release (or a given one)
    Upgrade {
        /// Release tag to install, e.g. v0.2.0 (default: latest)
        #[arg(long)]
        version: Option<String>,
        /// Install from a release archive, extracted offline bundle, or URL instead
        #[arg(long)]
        from: Option<String>,
        /// Only report whether a newer release exists
        #[arg(long)]
        check: bool,
    },
    /// Manage Python installations
    Python {
        #[command(subcommand)]
        command: PythonCommand,
    },
}

#[derive(Subcommand)]
enum ExportCommand {
    /// A Dockerfile that installs exactly what uv.lock pins
    Docker {
        /// Output file (default: Dockerfile in the project root; `-` for stdout)
        #[arg(short, long)]
        output: Option<PathBuf>,
    },
    /// A software bill of materials from the lockfile
    Sbom {
        /// cyclonedx (default) or spdx
        #[arg(long, default_value = "cyclonedx")]
        format: String,
        /// Output file (default: sbom.<format>.json in the project root; `-` for stdout)
        #[arg(short, long)]
        output: Option<PathBuf>,
    },
    /// A pinned, hashed requirements.txt for pip-only consumers
    Requirements {
        /// Output file (default: requirements.txt in the project root)
        #[arg(short, long)]
        output: Option<PathBuf>,
    },
    /// The lockfile's exact wheels for a target machine, for offline installs
    Wheelhouse {
        /// Directory to fill (default: ./wheelhouse)
        #[arg(short, long)]
        output: Option<PathBuf>,
        /// Target machine as <os>-<arch>, e.g. linux-x86_64, windows-x86_64, macos-aarch64 (default: this one)
        #[arg(long)]
        target: Option<String>,
        /// Target Python series, e.g. 3.12 (default: the project's pin)
        #[arg(long)]
        python: Option<String>,
    },
}

#[derive(Subcommand)]
enum ToolCommand {
    /// Run a tool, installing it into its own environment first if needed
    Run {
        /// Package providing the command, when it differs from the command name
        #[arg(long)]
        from: Option<String>,
        /// Python version for the tool's environment
        #[arg(long)]
        python: Option<String>,
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Install a tool and link its commands into ~/.local/bin
    Install {
        package: String,
        #[arg(long)]
        python: Option<String>,
    },
    /// Remove a tool and its linked commands
    Uninstall { package: String },
    /// List installed tools
    List,
}

#[derive(Subcommand)]
enum ProfileCommand {
    /// Create a profile (cpu, cu124, rocm6.2 …) holding these PyTorch-family packages
    Add {
        name: String,
        #[arg(required = true)]
        packages: Vec<String>,
    },
    /// List the project's profiles and which one fits this machine
    List,
}

#[derive(Subcommand)]
enum KeyCommand {
    /// Create the signing key (and its public key) in the config directory
    Generate {
        #[arg(long)]
        force: bool,
    },
    /// Print the public key and where the signing key is read from
    Show,
}

#[derive(Subcommand)]
enum KernelCommand {
    /// Register .venv as a Jupyter kernel (needs ipykernel in the env)
    Install {
        /// Kernel name (default: the project name)
        #[arg(long)]
        name: Option<String>,
    },
    /// Remove a kernel registered by vivar
    Uninstall { name: String },
    /// List Jupyter kernels
    List,
}

#[derive(Subcommand)]
enum SkillCommand {
    /// Install the skill for Claude Code and Codex (user-wide, or --project)
    Install {
        /// Into this project (.claude/skills, .agents/skills) instead of the home directories
        #[arg(long)]
        project: bool,
    },
    /// Print the skill
    Show,
}

#[derive(Subcommand)]
enum EnvCommand {
    /// List environments, Python builds and caches with sizes
    List,
}

#[derive(Subcommand)]
enum PythonCommand {
    /// Install a Python version
    Install { version: String },
    /// Remove an installed Python version
    Uninstall { version: String },
    /// Pin the project to a Python version and rebuild .venv on it
    Pin { version: String },
    /// List installed Python versions (`--all` adds the available downloads)
    List {
        #[arg(long)]
        all: bool,
    },
}

fn main() -> Result<()> {
    upgrade::cleanup();
    let cli = Cli::parse();
    let cwd = std::env::current_dir()?;

    // Commands always execute from the current directory so relative paths in
    // `vivar run` keep working; the project is only discovered for policy.
    let project = Project::find(&cwd)?;
    // Outside a project the org policy still applies (tools, scripts).
    let policy = match &project {
        Some(p) => p.policy()?,
        None => project::org_policy()?.map(|(_, p)| p).unwrap_or_default(),
    };
    let backend = backend_for(&policy, project.as_ref());

    match cli.command {
        Command::Init {
            name,
            python,
            no_sync,
            lib,
            template,
        } => {
            let template = match template.as_deref() {
                Some("library") => project::Template::Library,
                Some("service") => project::Template::Service,
                Some("notebook") => project::Template::Notebook,
                _ if lib => project::Template::Library,
                _ => project::Template::App,
            };
            if cwd.join(project::PYPROJECT).exists() {
                bail!(
                    "{} already exists; this is already a project",
                    cwd.display()
                );
            }
            let interpreter = venv::interpreter(python.as_deref())?;
            let name = name.unwrap_or_else(|| project::default_name(&cwd));
            project::init_files(&cwd, &name, interpreter.version, template)?;
            println!(
                "Initialized project `{name}` on CPython {}",
                interpreter.version_string()
            );
            if !no_sync {
                venv::ensure(&cwd, &name)?;
                // A template that declares dependencies or a package is synced
                // so its tasks work at once; a plain app without uv waits for
                // the first `add` rather than resolving an empty project online.
                let needs_sync = template != project::Template::App;
                if backend::uv_available() || needs_sync {
                    let result = backend.lock(&cwd).and_then(|_| {
                        if needs_sync {
                            backend.sync(&cwd)
                        } else {
                            Ok(())
                        }
                    });
                    match result {
                        Ok(()) => venv::mark_synced(&cwd),
                        Err(e) if !backend::uv_available() => {
                            println!("note: could not resolve the template's dependencies yet ({e:#}); run `vivar sync` when online")
                        }
                        Err(e) => return Err(e),
                    }
                } else {
                    println!("note: uv is not installed; uv.lock will be written on the first `vivar add`");
                }
            }
        }
        Command::Add {
            packages,
            group,
            editable,
            native,
            cuda,
        } => {
            let project = require(project, &cwd)?;
            // What is already declared is resolved along with the addition:
            // it answers to policy first, before anything is fetched or built.
            project.check_declared()?;
            project.check_requirements(&packages)?;
            if native {
                let names: Vec<String> = packages
                    .iter()
                    .map(|p| p.split_whitespace().next().unwrap_or(p).to_owned())
                    .collect();
                project.check_requirements(&names)?;
                for c in project.channels() {
                    policy.check_channel(&c)?;
                }
                transact(&project, &*backend, &cwd, None, || {
                    project::add_native(&project.root, &packages)?;
                    let backend = NativeBackend::new(&policy);
                    backend.lock(&cwd)?;
                    backend.sync(&cwd)?;
                    venv::mark_synced(project.venv_root());
                    after_install(&project, &policy)
                })?;
                return Ok(());
            }
            venv::ensure(project.venv_root(), &project.name())?;
            transact(&project, &*backend, &cwd, group.as_deref(), || {
                route_pytorch(&project, &policy, &packages, cuda.as_deref())?;
                backend.add(&cwd, &packages, group.as_deref(), editable)?;
                venv::mark_synced(project.venv_root());
                after_install(&project, &policy)
            })?;
        }
        Command::Remove { packages, native } => {
            let project = require(project, &cwd)?;
            if native {
                // Every name is checked before the manifest changes.
                let declared: Vec<String> = project
                    .native_dependencies()
                    .iter()
                    .map(|s| s.split_whitespace().next().unwrap_or(s).to_lowercase())
                    .collect();
                let missing: Vec<&String> = packages
                    .iter()
                    .filter(|p| !declared.contains(&p.to_lowercase()))
                    .collect();
                if !missing.is_empty() {
                    bail!(
                        "not declared as native dependencies: {}",
                        missing
                            .iter()
                            .map(|s| s.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    );
                }
                transact(&project, &*backend, &cwd, None, || {
                    project::remove_native(&project.root, &packages)?;
                    let backend = NativeBackend::new(&policy);
                    backend.lock(&cwd)?;
                    backend.sync(&cwd)?;
                    venv::mark_synced(project.venv_root());
                    Ok(())
                })?;
                return Ok(());
            }
            // What stays declared is re-resolved and installed: it answers
            // to policy like any lock or sync (what goes may be the very
            // thing policy objects to).
            project.check_declared_without(&packages)?;
            venv::ensure(project.venv_root(), &project.name())?;
            transact(&project, &*backend, &cwd, None, || {
                backend.remove(&cwd, &packages)?;
                after_install(&project, &policy)
            })?;
            venv::mark_synced(project.venv_root());
        }
        Command::Import { file, python } => {
            let imported = import::read(&file)?;
            // A poetry-only pyproject is converted inside the transaction below,
            // so a failed import leaves the original file behind.
            let (project, convert) = match project {
                Some(p) if p.has_project_table() => (p, false),
                Some(p) => (p, true),
                None => {
                    let python = python.clone().or(imported.python.clone());
                    let interpreter = venv::interpreter(python.as_deref())?;
                    let name = imported
                        .name
                        .clone()
                        .unwrap_or_else(|| project::default_name(&cwd));
                    project::init_files(&cwd, &name, interpreter.version, project::Template::App)?;
                    println!(
                        "Initialized project `{name}` on CPython {}",
                        interpreter.version_string()
                    );
                    (Project::require(&cwd)?, false)
                }
            };
            let policy = project.policy()?;
            let backend = backend_for(&policy, Some(&project));
            let all: Vec<String> = imported
                .requirements
                .iter()
                .map(|(_, r)| r.clone())
                .collect();
            policy.check_deny(&all)?;
            let mut groups: Vec<Option<String>> = Vec::new();
            for (g, _) in &imported.requirements {
                if !groups.contains(g) {
                    groups.push(g.clone());
                }
            }
            let root = project.root.clone();
            transact(&project, &*backend, &root, None, || {
                let project = if convert {
                    let name = imported.name.clone().unwrap_or_else(|| project.name());
                    let python = python.clone().or(imported.python.clone());
                    project::ensure_pep621(&root, &name, python.as_deref())?;
                    if !root.join(".python-version").exists() {
                        let interpreter = venv::interpreter(python.as_deref())?;
                        let [major, minor, _] = interpreter.version;
                        std::fs::write(root.join(".python-version"), format!("{major}.{minor}\n"))?;
                    }
                    project::write_defaults(&root)?;
                    println!(
                        "added [project] metadata to {}",
                        root.join(project::PYPROJECT).display()
                    );
                    Project::require(&root)?
                } else {
                    Project::require(&root)?
                };
                venv::ensure(project.venv_root(), &project.name())?;
                for group in &groups {
                    let reqs: Vec<String> = imported
                        .requirements
                        .iter()
                        .filter(|(g, _)| g == group)
                        .map(|(_, r)| r.clone())
                        .collect();
                    // A conda `pytorch-cuda` pin routes the PyTorch family only.
                    let family: Vec<String> = reqs
                        .iter()
                        .filter(|r| {
                            PYTORCH_FAMILY.contains(
                                &project::normalize(project::requirement_name(r)).as_str(),
                            )
                        })
                        .cloned()
                        .collect();
                    if !family.is_empty() {
                        route_pytorch(&project, &policy, &family, imported.cuda.as_deref())?;
                    }
                    let list = std::env::temp_dir()
                        .join(format!("vivar-import-{}.txt", std::process::id()));
                    std::fs::write(&list, reqs.join("\n") + "\n")?;
                    let added = backend.add_requirements(&root, &list, group.as_deref());
                    let _ = std::fs::remove_file(&list);
                    added?;
                    println!(
                        "added {} requirement(s){}",
                        reqs.len(),
                        group
                            .as_deref()
                            .map(|g| format!(" to group {g}"))
                            .unwrap_or_default()
                    );
                }
                venv::mark_synced(project.venv_root());
                after_install(&project, &policy)
            })?;
            for s in &imported.skipped {
                println!("skipped: {s}");
            }
            if !imported.skipped.is_empty() {
                println!("(conda-only packages and local sources need a hand; see README)");
            }
        }
        Command::Check {
            no_audit,
            no_verify,
            json,
        } => {
            let project = require(project, &cwd)?;
            std::process::exit(run_check(
                &project, &policy, &*backend, no_audit, no_verify, json,
            )?);
        }
        Command::Key { command } => match command {
            KeyCommand::Generate { force } => {
                let (secret, public) = sign::generate(force)?;
                println!(
                    "wrote bundle key to {} and its public key to {} (share the public key with the machines that unpack)",
                    secret.display(),
                    public.display()
                );
            }
            KeyCommand::Show => {
                match sign::public_key()? {
                    Some(public) => println!("public key: {}", sha256::hex(&public)),
                    None => println!("public key: none"),
                }
                println!(
                    "bundle key: {} (VIVAR_BUNDLE_KEY or {})",
                    if sign::key()?.is_some() {
                        "configured"
                    } else {
                        "none"
                    },
                    sign::key_path()?.display()
                );
            }
        },
        Command::Shell { env_file } => {
            let project = require(project, &cwd)?;
            venv::warn_if_stale(project.venv_root());
            let extra = runtime_env(&policy, env_file.as_deref())?;
            std::process::exit(venv::shell(project.venv_root(), &project.name(), &extra)?);
        }
        Command::Profile { command } => match command {
            ProfileCommand::Add { name, packages } => {
                let project = require(project, &cwd)?;
                project.check_requirements(&packages)?;
                venv::ensure(project.venv_root(), &project.name())?;
                transact(&project, &*backend, &cwd, Some(&name), || {
                    project::declare_profile(&project.root, &name, &packages)?;
                    // uv adds to the group without installing it; a new profile is
                    // installed and made the active one, so policy sees the packages.
                    backend.add(&cwd, &packages, Some(&name), false)?;
                    backend.sync_group(&cwd, Some(&name))?;
                    venv::mark_profile(project.venv_root(), Some(&name));
                    venv::mark_synced(project.venv_root());
                    after_install(&project, &policy)
                })?;
                println!(
                    "profile `{name}` installed and active; `vivar sync --profile <name>` or `--profile auto` switches"
                );
            }
            ProfileCommand::List => {
                let project = require(project, &cwd)?;
                let profiles = project.profiles();
                if profiles.is_empty() {
                    println!(
                        "no profiles; `vivar profile add cu124 torch torchvision` creates one"
                    );
                }
                let gpu = gpu::detect();
                let pick = gpu::profile_for(&gpu, &profiles);
                for p in &profiles {
                    println!(
                        "{p}{}",
                        if Some(p) == pick {
                            "  (fits this machine)"
                        } else {
                            ""
                        }
                    );
                }
                println!("this machine: {}", gpu::describe(&gpu));
            }
        },
        Command::Kernel { command } => match command {
            KernelCommand::Install { name } => {
                let project = require(project, &cwd)?;
                kernel::install(project.venv_root(), &project.name(), name.as_deref())?;
            }
            KernelCommand::Uninstall { name } => kernel::uninstall(&name)?,
            KernelCommand::List => kernel::list()?,
        },
        Command::Policy { json } => print_policy(project.as_ref(), &policy, json)?,
        Command::Lock => {
            let project = require(project, &cwd)?;
            project.check_declared()?;
            backend.lock(&cwd)?;
            check_hashes(&project, &policy)?;
        }
        Command::Sync { profile, extra } => {
            let project = require(project, &cwd)?;
            project.check_declared()?;
            venv::ensure(project.venv_root(), &project.name())?;
            let profile = match profile.as_deref() {
                None => None,
                Some("auto") => {
                    let profiles = project.profiles();
                    let gpu = gpu::detect();
                    let pick = gpu::profile_for(&gpu, &profiles).cloned();
                    match &pick {
                        Some(p) => println!("profile `{p}` for {}", gpu::describe(&gpu)),
                        None => println!(
                            "no profile fits {}; syncing the default groups",
                            gpu::describe(&gpu)
                        ),
                    }
                    pick
                }
                Some(name) => {
                    if !project.profiles().iter().any(|p| p == name) {
                        bail!("no profile named {name}; `vivar profile list` shows them");
                    }
                    Some(name.to_owned())
                }
            };
            let (groups, extras) = selection(&project, profile.as_deref(), &extra)?;
            check_lock(&project, &policy)?;
            backend.sync_with(&cwd, &groups, &extras)?;
            venv::mark_profile(project.venv_root(), profile.as_deref());
            venv::mark_synced(project.venv_root());
            after_install(&project, &policy)?;
        }
        Command::Run { env_file, args } => {
            let first = args[0].as_str();
            let extra = runtime_env(&policy, env_file.as_deref())?;
            // A PEP 723 script carries its own environment.
            let script = std::path::Path::new(first);
            if first.ends_with(".py")
                && script.is_file()
                && tool::script_metadata(script)?.is_some()
            {
                std::process::exit(tool::run_script(
                    &*backend,
                    &policy,
                    script,
                    &args[1..],
                    &extra,
                )?);
            }
            let project = require(project, &cwd)?;
            project.check_declared()?;
            venv::warn_if_stale(project.venv_root());
            let args = match project.script(first) {
                Some(task) => {
                    let mut full = split_command(&task);
                    full.extend_from_slice(&args[1..]);
                    full
                }
                None => args,
            };
            std::process::exit(venv::run(project.venv_root(), &args, &extra)?);
        }
        Command::Outdated { json } => {
            require(project, &cwd)?;
            let changes = backend.outdated(&cwd)?;
            if json {
                let items: Vec<String> = changes.iter().map(backend::Change::json).collect();
                println!("[{}]", items.join(","));
            } else if changes.is_empty() {
                println!("No lockfile changes detected");
            } else {
                for c in &changes {
                    println!("{}", c.describe(false));
                }
            }
        }
        Command::UpgradeDeps { packages } => {
            let project = require(project, &cwd)?;
            project.check_declared()?;
            backend.upgrade(&cwd, &packages, false)?;
            check_hashes(&project, &policy)?;
            backend.sync(&cwd)?;
            venv::mark_synced(project.venv_root());
            after_install(&project, &policy)?;
        }
        Command::Tree { depth, json } => {
            let project = require(project, &cwd)?;
            let lock = lock::Lock::read(project.venv_root())?;
            print!(
                "{}",
                if json {
                    lock.tree_json(depth)
                } else {
                    lock.tree(depth)
                }
            );
        }
        Command::Why { package, json } => {
            let project = require(project, &cwd)?;
            let name = project::normalize(&package);
            let lock = lock::Lock::read(project.venv_root())?;
            let paths = lock.why(&name);
            if paths.is_empty() {
                bail!("{name} is not in the lockfile");
            }
            if json {
                let chains: Vec<String> = paths
                    .iter()
                    .map(|path| {
                        let hops: Vec<String> = path
                            .iter()
                            .map(|p| {
                                format!(
                                    "{{\"name\":{},\"version\":{}}}",
                                    json::quote(&p.name),
                                    json::quote(&p.version)
                                )
                            })
                            .collect();
                        format!("[{}]", hops.join(","))
                    })
                    .collect();
                println!("[{}]", chains.join(","));
                return Ok(());
            }
            for path in paths {
                let chain: Vec<String> = path
                    .iter()
                    .map(|p| format!("{} v{}", p.name, p.version))
                    .collect();
                println!("{}", chain.join(" -> "));
            }
        }
        Command::Licenses { json } => {
            let project = require(project, &cwd)?;
            let venv = project.venv_root().join(".venv");
            let dists = licenses::inventory(&venv)?;
            if json {
                let items: Vec<String> = dists
                    .iter()
                    .map(|d| {
                        format!(
                            "{{\"name\":{},\"version\":{},\"license\":{}}}",
                            json::quote(&d.name),
                            json::quote(&d.version),
                            json::quote(&d.license)
                        )
                    })
                    .collect();
                println!("[{}]", items.join(","));
                return Ok(());
            }
            for d in dists {
                println!(
                    "{:<32} {:<14} {}",
                    d.name,
                    d.version,
                    if d.license.is_empty() {
                        "(none declared)"
                    } else {
                        &d.license
                    }
                );
            }
        }
        Command::Audit { json } => {
            let project = require(project, &cwd)?;
            let findings = audit::run(project.venv_root())?;
            if json {
                let items: Vec<String> = findings
                    .iter()
                    .map(|f| {
                        let ids: Vec<String> = f.ids.iter().map(|i| json::quote(i)).collect();
                        format!(
                            "{{\"name\":{},\"version\":{},\"vulnerabilities\":[{}]}}",
                            json::quote(&f.name),
                            json::quote(&f.version),
                            ids.join(",")
                        )
                    })
                    .collect();
                println!("[{}]", items.join(","));
                if !findings.is_empty() {
                    std::process::exit(1);
                }
                return Ok(());
            }
            if findings.is_empty() {
                println!("no known vulnerabilities in the locked packages");
            } else {
                for f in &findings {
                    println!("{} {}: {}", f.name, f.version, f.ids.join(", "));
                }
                bail!("{} vulnerable package(s)", findings.len());
            }
        }
        Command::Build => {
            // Build requirements answer to policy before uv or the native
            // builder installs them.
            require(project, &cwd)?.check_declared()?;
            backend.build(&cwd)?;
        }
        Command::Publish {
            files,
            repository_url,
            token,
            username,
            password,
            skip_existing,
            dry_run,
        } => {
            let files = if files.is_empty() {
                let root = project
                    .as_ref()
                    .map(|p| p.root.clone())
                    .unwrap_or_else(|| cwd.clone());
                publish::dist_files(&root)?
            } else {
                files
            };
            let opts = publish::Options {
                repository: repository_url
                    .or_else(|| std::env::var("VIVAR_PUBLISH_URL").ok())
                    .unwrap_or_else(|| publish::DEFAULT_URL.to_owned()),
                username,
                password: token.or(password),
                skip_existing,
                dry_run,
            };
            let (sent, skipped) = publish::run(&files, &opts)?;
            if !dry_run {
                println!(
                    "published {sent} file(s) to {}{}",
                    opts.repository,
                    if skipped > 0 {
                        format!(", {skipped} already there")
                    } else {
                        String::new()
                    }
                );
            }
        }
        Command::Export { command } => match command {
            ExportCommand::Sbom { format, output } => {
                let project = require(project, &cwd)?;
                let fmt = match format.to_lowercase().as_str() {
                    "cyclonedx" | "cdx" => sbom::Format::CycloneDx,
                    "spdx" => sbom::Format::Spdx,
                    other => bail!("unknown SBOM format {other}; use cyclonedx or spdx"),
                };
                let text = sbom::generate(&project, fmt)?;
                match output.as_deref().and_then(|p| p.to_str()) {
                    Some("-") => print!("{text}"),
                    _ => {
                        let path = output.unwrap_or_else(|| {
                            project
                                .root
                                .join(format!("sbom.{}.json", format.to_lowercase()))
                        });
                        std::fs::write(&path, text)?;
                        println!("wrote {}", path.display());
                    }
                }
            }
            ExportCommand::Requirements { output } => {
                let project = require(project, &cwd)?;
                let path = output.unwrap_or_else(|| project.root.join("requirements.txt"));
                backend.export_requirements(&cwd, &path)?;
                println!("wrote {}", path.display());
            }
            ExportCommand::Wheelhouse {
                output,
                target,
                python,
            } => {
                let project = require(project, &cwd)?;
                let python = python
                    .or_else(|| {
                        std::fs::read_to_string(project.venv_root().join(".python-version"))
                            .ok()
                            .map(|s| s.trim().to_owned())
                    })
                    .unwrap_or_else(|| "3.12".to_owned());
                let target = wheelhouse::Target::new(target.as_deref(), &python)?;
                let out = output.unwrap_or_else(|| cwd.join("wheelhouse"));
                // The lock is what gets exported: it answers to policy first.
                check_hashes(&project, &policy)?;
                let summary = wheelhouse::export(project.venv_root(), &target, &out, &policy)?;
                println!("{summary}");
                println!(
                    "on the target machine set [tool.vivar.policy] index-url = {:?}",
                    out.display().to_string()
                );
            }
            ExportCommand::Docker { output } => {
                let project = require(project, &cwd)?;
                let text = export::dockerfile(&project, &policy)?;
                match output.as_deref().and_then(|p| p.to_str()) {
                    Some("-") => print!("{text}"),
                    _ => {
                        let path = output.unwrap_or_else(|| project.root.join("Dockerfile"));
                        std::fs::write(&path, text)?;
                        println!("wrote {}", path.display());
                    }
                }
            }
        },
        Command::Diff {
            a,
            b,
            patch,
            output,
        } => {
            if patch {
                let out = output.unwrap_or_else(|| {
                    let name = b.file_name().unwrap_or_default().to_string_lossy();
                    PathBuf::from(format!(
                        "{}.delta.tar.gz",
                        name.trim_end_matches(".tar.gz")
                            .trim_end_matches(".tar.zst")
                    ))
                });
                println!("{}", bundle::make_delta(&a, &b, &out)?);
                return Ok(());
            }
            let out = bundle::diff(&a, &b)?;
            if out.is_empty() {
                println!("no differences");
            } else {
                print!("{out}");
            }
        }
        Command::Tool { command } => match command {
            ToolCommand::Run { from, python, args } => {
                let code = tool::run(
                    &*backend,
                    &policy,
                    from.as_deref(),
                    &args[0],
                    &args[1..],
                    python.as_deref(),
                )?;
                std::process::exit(code);
            }
            ToolCommand::Install { package, python } => {
                tool::install(&*backend, &policy, &package, python.as_deref())?
            }
            ToolCommand::Uninstall { package } => tool::uninstall(&package)?,
            ToolCommand::List => tool::list()?,
        },
        Command::Doctor => std::process::exit(doctor::run(&cwd)?),
        Command::Env { command } => match command {
            EnvCommand::List => envs::list(&cwd)?,
        },
        Command::Clean { tools, store } => envs::clean(tools, store)?,
        Command::Completions { shell } => {
            clap_complete::generate(shell, &mut Cli::command(), "vivar", &mut std::io::stdout());
        }
        Command::Man { dir } => {
            let names = man::write_all(&Cli::command(), &dir)?;
            println!("wrote {} man pages to {}", names.len(), dir.display());
        }
        Command::Skill { command } => match command {
            SkillCommand::Install {
                project: in_project,
            } => {
                let root = match (in_project, &project) {
                    (true, Some(p)) => Some(p.root.clone()),
                    (true, None) => Some(cwd.clone()),
                    (false, _) => None,
                };
                for path in skill::install(root.as_deref())? {
                    println!("installed {}", path.display());
                }
            }
            SkillCommand::Show => print!("{}", skill::SKILL),
        },
        Command::Pack {
            output,
            slim,
            target,
            python,
            zstd,
            use_host_cuda,
            profile,
            sign,
            standalone,
        } => {
            let project = require(project, &cwd)?;
            project.check_declared()?;
            let profile = profile.or_else(|| venv::current_profile(project.venv_root()));
            if let Some(p) = &profile {
                if !project.profiles().iter().any(|x| x == p) {
                    bail!("no profile named {p}; `vivar profile list` shows them");
                }
            }
            let opts = bundle::PackOptions {
                slim,
                zstd,
                host_cuda: use_host_cuda,
                sign,
            };
            let archive = match target {
                Some(target) => {
                    let python = python
                        .or_else(|| {
                            std::fs::read_to_string(project.venv_root().join(".python-version"))
                                .ok()
                                .map(|s| s.trim().to_owned())
                        })
                        .unwrap_or_else(|| "3.12".to_owned());
                    let series = python.split('+').next().unwrap_or(&python);
                    let t = wheelhouse::Target::new(Some(&target), series)?;
                    check_hashes(&project, &policy)?;
                    if standalone {
                        // Its files are signed or edited later, so none may
                        // be a link into the shared store.
                        std::env::set_var("VIVAR_LINK_MODE", "copy");
                        bundle::pack_standalone(
                            &policy,
                            &project,
                            output.as_deref(),
                            t.os(),
                            t.arch(),
                            &python,
                            profile.as_deref(),
                        )?;
                        return Ok(());
                    }
                    bundle::pack_for_target(
                        &*backend,
                        &policy,
                        project.venv_root(),
                        &project.name(),
                        output.as_deref(),
                        t.os(),
                        t.arch(),
                        &python,
                        profile.as_deref(),
                        opts,
                    )?
                }
                None => {
                    venv::ensure(project.venv_root(), &project.name())?;
                    let (groups, extras) = selection(&project, profile.as_deref(), &[])?;
                    check_lock(&project, &policy)?;
                    backend.sync_with(&cwd, &groups, &extras)?;
                    venv::mark_synced(project.venv_root());
                    venv::mark_profile(project.venv_root(), profile.as_deref());
                    after_install(&project, &policy)?;
                    bundle::pack(
                        project.venv_root(),
                        &project.name(),
                        output.as_deref(),
                        opts,
                    )?
                }
            };
            let size = std::fs::metadata(&archive).map(|m| m.len()).unwrap_or(0);
            println!(
                "Packed {} ({:.1} MB). Unpack elsewhere with `vivar unpack {}`",
                archive.display(),
                size as f64 / 1e6,
                archive.file_name().unwrap_or_default().to_string_lossy()
            );
        }
        Command::Unpack {
            archive,
            dest,
            apply,
            require_signature,
            dedupe_with,
            not_before,
        } => {
            let require_signature = require_signature || policy.require_signed_bundles;
            let trust = sign::Trust {
                keys: policy.trusted_keys.clone(),
                locked: policy.locked,
            };
            if apply {
                let dir = dest.ok_or_else(|| {
                    anyhow::anyhow!("--apply needs the unpacked bundle directory")
                })?;
                bundle::apply_delta(&archive, &dir, require_signature, &trust)?;
                return Ok(());
            }
            let dest = dest.unwrap_or_else(|| {
                let stem = archive.file_name().unwrap_or_default().to_string_lossy();
                PathBuf::from(
                    stem.trim_end_matches(".tar.gz")
                        .trim_end_matches(".tgz")
                        .trim_end_matches(".tar.zst"),
                )
            });
            let dest = bundle::unpack(
                &archive,
                &dest,
                require_signature,
                &trust,
                dedupe_with.as_deref(),
                not_before.as_deref(),
            )?;
            let bin = dest.join(".venv").join(venv::BIN);
            if cfg!(windows) {
                println!(
                    "Unpacked to {}\n  activate:  {}\n  or run:    {}",
                    dest.display(),
                    bin.join("activate").display(),
                    bin.join("python.exe").display()
                );
            } else {
                println!(
                    "Unpacked to {}\n  activate:  source {}\n  or run:    {}",
                    dest.display(),
                    bin.join("activate").display(),
                    bin.join("python").display()
                );
            }
        }
        Command::Verify {
            path,
            allow_missing_gpu,
            verbose,
            json,
            static_only,
            min_vram,
        } => {
            let base = match path {
                Some(p) => p,
                None => project
                    .as_ref()
                    .map(|p| p.venv_root().to_path_buf())
                    .unwrap_or(cwd),
            };
            // An archive, or a bundle built for another machine, cannot be
            // run here: check what its files say instead.
            let foreign = base.is_dir()
                && base.join(bundle::MANIFEST).is_file()
                && bundle::platform_of(&base).is_ok_and(|p| p != bundle::platform());
            if static_only || base.is_file() || foreign {
                let report = bundle::verify_static(&base)?;
                if json {
                    print!("{}", report.json(&base));
                } else {
                    print!("{}", report.text());
                }
                std::process::exit(if report.errors() > 0 { 1 } else { 0 });
            }
            let venv = verify::find_venv(&base)?;
            let (mut code, mut report) =
                verify::run(&venv, allow_missing_gpu, verbose, json, min_vram)?;
            // An unpacked bundle also carries checksums: report anything changed since packing.
            let bundle_dir = venv.parent().unwrap_or(&venv);
            if bundle_dir.join(bundle::CHECKSUMS).is_file() {
                let bad = bundle::verify_checksums(bundle_dir)?;
                if json {
                    // Fold the integrity result into the report's single JSON object.
                    let items: Vec<String> = bad.iter().map(|b| json::quote(b)).collect();
                    let body = report
                        .trim_end()
                        .strip_suffix('}')
                        .unwrap_or("{")
                        .to_owned();
                    report = format!(
                        "{body},\n  \"integrity\": {{\"changed\": [{}]}}\n}}\n",
                        items.join(",")
                    );
                } else if bad.is_empty() {
                    println!("integrity: all bundled files match their checksums");
                } else {
                    println!(
                        "integrity: {} file(s) changed since the bundle was packed:",
                        bad.len()
                    );
                    for b in bad.iter().take(20) {
                        println!("  {b}");
                    }
                }
                if !bad.is_empty() {
                    code = 1;
                }
            }
            print!("{report}");
            std::process::exit(code);
        }
        Command::Upgrade {
            version,
            from,
            check,
        } => {
            if check {
                upgrade::check()?
            } else {
                upgrade::run(version.as_deref(), from.as_deref())?
            }
        }
        Command::Python { command } => match command {
            PythonCommand::Install { version } => {
                python::install(&version)?;
            }
            PythonCommand::Uninstall { version } => python::uninstall(&version)?,
            PythonCommand::Pin { version } => {
                let project = require(project, &cwd)?;
                project.check_declared()?;
                let interpreter = venv::interpreter(Some(&version))?;
                // The pin lives where the env lives (the workspace root for members).
                let root = project.venv_root().to_path_buf();
                project::pin_python(&root, &project.root, interpreter.version)?;
                println!(
                    "pinned {} to CPython {}",
                    project.name(),
                    interpreter.version_string()
                );
                let venv_dir = root.join(".venv");
                let current =
                    std::fs::read_to_string(venv_dir.join("pyvenv.cfg")).unwrap_or_default();
                let [major, minor, _] = interpreter.version;
                if venv_dir.exists()
                    && !current.contains(&format!("version_info = {major}.{minor}."))
                {
                    // The env is regenerable; rebuild it on the new interpreter.
                    std::fs::remove_dir_all(&venv_dir)?;
                    venv::ensure(&root, &project.name())?;
                    if backend::uv_available() && root.join(lock::LOCKFILE).exists() {
                        backend.lock(&cwd)?;
                        backend.sync(&cwd)?;
                        venv::mark_synced(&root);
                        after_install(&project, &policy)?;
                    }
                }
            }
            PythonCommand::List { all } => python::list(all)?,
        },
    }
    Ok(())
}

/// `vivar check`: every gate in one pass. Returns the exit code.
fn run_check(
    project: &Project,
    policy: &project::Policy,
    backend: &dyn Backend,
    no_audit: bool,
    no_verify: bool,
    json: bool,
) -> Result<i32> {
    let mut results: Vec<(&'static str, &'static str, String)> = Vec::new();
    record(
        &mut results,
        "policy",
        project
            .check_declared()
            .map(|()| "declared dependencies pass the deny list".to_owned()),
    );
    record(
        &mut results,
        "lock",
        backend
            .lock_check(&project.root)
            .map(|()| "uv.lock is present and up to date".to_owned()),
    );
    record(
        &mut results,
        "hashes",
        check_hashes(project, policy).map(|()| {
            if policy.require_hashes {
                "all artifacts hashed and from the index".to_owned()
            } else if policy.locked && policy.index_url.is_some() {
                "all artifacts from the locked index".to_owned()
            } else {
                "not required by policy".to_owned()
            }
        }),
    );
    let venv_dir = project.venv_root().join(".venv");
    let has_env = venv_dir.join("pyvenv.cfg").is_file();
    // A project that is only packed (`native-python = false`) has none.
    let syncable = nativedeps::check_syncable(project).is_ok();
    record(
        &mut results,
        "env",
        if !syncable {
            Ok("none: packed with --standalone, not synced".to_owned())
        } else if has_env {
            Ok("present".to_owned())
        } else {
            Err(anyhow::anyhow!("no .venv; run `vivar sync`"))
        },
    );
    if syncable {
        record(
            &mut results,
            "licenses",
            licenses::check(
                &venv_dir,
                policy.allow_licenses.as_deref(),
                &policy.license_exceptions,
            )
            .map(|()| {
                if policy.allow_licenses.is_some() {
                    "all within the allowlist".to_owned()
                } else {
                    "no allowlist set".to_owned()
                }
            }),
        );
    } else {
        results.push(("licenses", "skipped", "checked when packed".to_owned()));
    }
    if no_audit {
        results.push(("audit", "skipped", "--no-audit".to_owned()));
    } else {
        record(
            &mut results,
            "audit",
            audit::run(project.venv_root()).and_then(|f| {
                if f.is_empty() {
                    Ok("no known vulnerabilities".to_owned())
                } else {
                    let list: Vec<String> = f
                        .iter()
                        .map(|x| format!("{} {} ({})", x.name, x.version, x.ids.join(", ")))
                        .collect();
                    Err(anyhow::anyhow!(
                        "{} vulnerable package(s): {}",
                        f.len(),
                        list.join("; ")
                    ))
                }
            }),
        );
    }
    if no_verify {
        results.push(("verify", "skipped", "--no-verify".to_owned()));
    } else if syncable && has_env {
        // An unpacked bundle also gets its checksums re-verified, as `vivar verify` does.
        let integrity = if project.venv_root().join(bundle::CHECKSUMS).is_file() {
            bundle::verify_checksums(project.venv_root()).unwrap_or_else(|e| vec![e.to_string()])
        } else {
            Vec::new()
        };
        record(
            &mut results,
            "verify",
            verify::run(&venv_dir, false, false, true, None).and_then(|(code, _)| {
                if !integrity.is_empty() {
                    Err(anyhow::anyhow!(
                        "{} bundled file(s) changed since packing",
                        integrity.len()
                    ))
                } else if code == 0 {
                    Ok("every package imports and loads".to_owned())
                } else {
                    Err(anyhow::anyhow!(
                        "verify found problems; run `vivar verify` for details"
                    ))
                }
            }),
        );
    } else {
        results.push(("verify", "skipped", "no environment".to_owned()));
    }
    let failed = results.iter().filter(|(_, s, _)| *s == "fail").count();
    if json {
        let items: Vec<String> = results
            .iter()
            .map(|(n, st, d)| {
                format!(
                    "{{\"check\":{},\"status\":{},\"detail\":{}}}",
                    json::quote(n),
                    json::quote(st),
                    json::quote(d)
                )
            })
            .collect();
        println!(
            "{{\"ok\":{},\"checks\":[{}]}}",
            failed == 0,
            items.join(",")
        );
    } else {
        for (n, st, d) in &results {
            let tag = match *st {
                "ok" => "ok  ",
                "fail" => "FAIL",
                _ => "skip",
            };
            println!("{tag} {n:<9} {d}");
        }
        println!(
            "{}",
            if failed == 0 {
                "all checks passed"
            } else {
                "checks failed"
            }
        );
    }
    Ok(if failed == 0 { 0 } else { 1 })
}

/// Runs `op` (an add or a profile add) so that a failure, including a policy
/// rejection after install, leaves the project files and the environment as
/// they were: pyproject.toml and uv.lock are restored, and the env is re-synced
/// only if something actually changed in it.
fn record(
    results: &mut Vec<(&'static str, &'static str, String)>,
    name: &'static str,
    r: Result<String>,
) {
    match r {
        Ok(detail) => results.push((name, "ok", detail)),
        Err(e) => results.push((name, "fail", e.to_string())),
    }
}

fn transact(
    project: &Project,
    backend: &dyn Backend,
    cwd: &std::path::Path,
    group: Option<&str>,
    op: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let venv_dir = project.venv_root().join(".venv");
    let files = [
        project.root.join(project::PYPROJECT),
        project.venv_root().join(lock::LOCKFILE),
        project.venv_root().join(".python-version"),
        project.venv_root().join(nativedeps::LOCKFILE),
    ];
    let snapshot: Vec<Option<Vec<u8>>> = files.iter().map(|p| std::fs::read(p).ok()).collect();
    let env_before = venv::fingerprint(&venv_dir);
    // Only what the operation itself creates may be removed on failure: a
    // directory that didn't exist, or an empty one it was allowed to fill
    // (`venv::create` refuses anything else that isn't already an environment).
    let had_env = venv_dir.join("pyvenv.cfg").exists();
    let ours_to_remove = !venv_dir.exists()
        || (!had_env
            && std::fs::read_dir(&venv_dir)
                .map(|mut d| d.next().is_none())
                .unwrap_or(false));
    let profile_before = venv::current_profile(project.venv_root());
    let Err(e) = op() else {
        return Ok(());
    };
    println!("rolling back");
    let lock_changed = std::fs::read(&files[1]).ok() != snapshot[1];
    for (path, contents) in files.iter().zip(snapshot) {
        match contents {
            Some(bytes) => std::fs::write(path, bytes)?,
            None => {
                let _ = std::fs::remove_file(path);
            }
        }
    }
    if ours_to_remove && venv_dir.exists() {
        // The operation created the environment (a fresh import, a converted
        // poetry project), finished or not: there is nothing to sync back to,
        // so it goes, and a retry starts clean. A `.venv` that is a symlink
        // (someone's redirect to another disk) keeps the link; its target,
        // empty before, is emptied again.
        let is_link = std::fs::symlink_metadata(&venv_dir)
            .map(|m| m.is_symlink())
            .unwrap_or(false);
        if is_link {
            if let Ok(entries) = std::fs::read_dir(&venv_dir) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    let _ = if path.is_dir() && !path.is_symlink() {
                        std::fs::remove_dir_all(&path)
                    } else {
                        std::fs::remove_file(&path)
                    };
                }
            }
        } else {
            let _ = std::fs::remove_dir_all(&venv_dir);
        }
        return Err(e);
    }
    // A poetry-only manifest is the one thing uv cannot sync against; a virtual
    // uv project (a workspace root with only dependency groups) is fine.
    let restored_poetry_only = Project::load(&project.root)
        .map(|p| p.is_poetry_only())
        .unwrap_or(false);
    if restored_poetry_only {
        println!(
            "note: {} is a poetry-only manifest after the rollback, so .venv was left as it is",
            project.root.join(project::PYPROJECT).display()
        );
        return Err(e);
    }
    if lock_changed || venv::fingerprint(&venv_dir) != env_before {
        // Back to what was installed before: the previously active profile (it
        // belongs to the project that owns the env, the workspace root for a
        // member) plus the plain group being added to. Never a second profile:
        // profiles exclude each other and the sync would be refused.
        let member = Project::load(&project.root).ok();
        let owner = Project::load(project.venv_root()).ok();
        let profiles: Vec<String> = owner
            .iter()
            .chain(member.iter())
            .flat_map(|p| p.profiles())
            .collect();
        let exists = |g: &str| {
            owner
                .as_ref()
                .is_some_and(|p| p.has_group(g) || p.has_extra(g))
                || member
                    .as_ref()
                    .is_some_and(|p| p.has_group(g) || p.has_extra(g))
        };
        let is_extra = |g: &str| {
            let via = |p: &Project| !p.profile_selector(g).is_group();
            owner.as_ref().is_some_and(via) || member.as_ref().is_some_and(via)
        };
        let profile = profile_before.as_deref().filter(|p| exists(p));
        let mut groups: Vec<&str> = Vec::new();
        let mut extras: Vec<&str> = Vec::new();
        if let Some(p) = profile {
            if is_extra(p) {
                extras.push(p);
            } else {
                groups.push(p);
            }
        }
        if let Some(g) =
            group.filter(|g| exists(g) && !groups.contains(g) && !profiles.iter().any(|p| p == g))
        {
            groups.push(g);
        }
        let _ = backend.sync_with(cwd, &groups, &extras);
        venv::mark_profile(project.venv_root(), profile);
        venv::mark_synced(project.venv_root());
    }
    Err(e)
}

/// Environment for `run`/`shell`: the policy's variables, then the env file's.
fn runtime_env(
    policy: &project::Policy,
    env_file: Option<&std::path::Path>,
) -> Result<Vec<(String, String)>> {
    let mut vars: Vec<(String, String)> = policy
        .runtime_env()
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect();
    if let Some(path) = env_file {
        vars.extend(venv::read_env_file(path)?);
    }
    Ok(vars)
}

/// Packages that come from PyTorch's own indexes rather than PyPI.
const PYTORCH_FAMILY: &[&str] = &["torch", "torchvision", "torchaudio"];

/// `vivar add torch`: pick the PyTorch build for this machine's GPU unless told
/// otherwise (`--cuda 12.4`, `cpu`, `rocm6.2`, or `none` to leave PyPI alone).
fn route_pytorch(
    project: &Project,
    policy: &project::Policy,
    packages: &[String],
    cuda: Option<&str>,
) -> Result<()> {
    // A locked index is where torch comes from too: no routing to
    // download.pytorch.org, asked for or automatic.
    if policy.locked_index() {
        if let Some(variant) = cuda.filter(|c| *c != "none" && *c != "auto") {
            bail!(
                "--cuda {variant} would route PyTorch to download.pytorch.org, which the locked policy index does not allow"
            );
        }
        return Ok(());
    }
    let family: Vec<String> = packages
        .iter()
        .filter(|p| {
            PYTORCH_FAMILY.contains(&project::normalize(project::requirement_name(p)).as_str())
        })
        .cloned()
        .collect();
    let (variant, targets) = match cuda {
        Some("none") => (None, Vec::new()),
        Some("auto") | None => {
            if family.is_empty() {
                return Ok(());
            }
            let gpu = gpu::detect();
            let variant = gpu::pytorch_variant(&gpu);
            match &variant {
                Some(v) => println!("{}: using PyTorch's {v} wheels", gpu::describe(&gpu)),
                None => println!(
                    "{}: using PyPI's default PyTorch wheels",
                    gpu::describe(&gpu)
                ),
            }
            (variant, family)
        }
        Some(explicit) => (Some(explicit.to_owned()), packages.to_vec()),
    };
    if let (Some(variant), false) = (variant, targets.is_empty()) {
        project::route_to_pytorch_index(&project.root, &targets, &variant, None)?;
    }
    Ok(())
}

/// `vivar policy`: the merged policy, then each layer that contributed.
fn print_policy(project: Option<&Project>, policy: &project::Policy, json: bool) -> Result<()> {
    let org = project::org_policy()?;
    let system = project::system_policy_path();
    if json {
        let list = |v: &[String]| {
            let items: Vec<String> = v.iter().map(|s| json::quote(s)).collect();
            format!("[{}]", items.join(","))
        };
        let path_json = |p: &std::path::Path| json::quote(&p.display().to_string());
        println!(
            "{{\"deny\":{},\"index-url\":{},\"allow-licenses\":{},\"license-exceptions\":{},\"require-hashes\":{},\"require-wheels\":{},\"telemetry\":{},\"network\":{},\"require-signed-bundles\":{},\"trusted-keys\":{},\"locked\":{},\"artifact-hosts\":{},\"blocked-channels\":{},\"allow-anaconda-defaults\":{},\"conda-url\":{},\"sources\":{{\"project\":{},\"workspace\":{},\"org\":{},\"system\":{}}}}}",
            list(&policy.deny),
            policy.index_url.as_deref().map_or("null".to_owned(), json::quote),
            policy.allow_licenses.as_deref().map_or("null".to_owned(), list),
            list(&policy.license_exceptions),
            policy.require_hashes,
            policy.require_wheels,
            if policy.telemetry_off { "\"off\"" } else { "\"on\"" },
            if policy.offline { "\"offline\"" } else { "\"online\"" },
            policy.require_signed_bundles,
            list(&policy.trusted_keys),
            policy.locked,
            list(&policy.artifact_hosts),
            list(&policy.blocked_channels),
            policy.allow_anaconda_defaults.unwrap_or(false),
            policy.conda_url.as_deref().map_or("null".to_owned(), json::quote),
            project.map_or("null".to_owned(), |p| path_json(&p.root.join(project::PYPROJECT))),
            project
                .and_then(|p| p.workspace.as_deref())
                .map_or("null".to_owned(), |w| path_json(&w.root.join(project::PYPROJECT))),
            org.as_ref().map_or("null".to_owned(), |(p, _)| path_json(p)),
            Some(system.as_path())
                .filter(|p| p.is_file() && org.as_ref().is_some_and(|(o, _)| o != *p))
                .map_or("null".to_owned(), path_json),
        );
        return Ok(());
    }
    println!("effective policy");
    println!(
        "  deny:               {}",
        if policy.deny.is_empty() {
            "(none)".to_owned()
        } else {
            policy.deny.join(", ")
        }
    );
    println!(
        "  index-url:          {}",
        policy.index_url.as_deref().unwrap_or("PyPI")
    );
    println!(
        "  allow-licenses:     {}",
        match &policy.allow_licenses {
            None => "(any)".to_owned(),
            Some(l) if l.is_empty() =>
                "(nothing: the policies have no license in common)".to_owned(),
            Some(l) => l.join(", "),
        }
    );
    if !policy.license_exceptions.is_empty() {
        println!(
            "  license-exceptions: {}",
            policy.license_exceptions.join(", ")
        );
    }
    println!("  require-hashes:     {}", policy.require_hashes);
    println!("  require-wheels:     {}", policy.require_wheels);
    println!(
        "  telemetry:          {}",
        if policy.telemetry_off { "off" } else { "on" }
    );
    println!(
        "  network:            {}",
        if policy.offline { "offline" } else { "online" }
    );
    println!(
        "  signed bundles:     {}",
        if policy.require_signed_bundles {
            "required"
        } else {
            "optional"
        }
    );
    if !policy.trusted_keys.is_empty() {
        println!("  trusted-keys:       {}", policy.trusted_keys.join(", "));
    }
    if !policy.artifact_hosts.is_empty() {
        println!("  artifact-hosts:     {}", policy.artifact_hosts.join(", "));
    }
    if let Some(url) = &policy.conda_url {
        println!("  conda-url:          {url}");
    }
    if !policy.blocked_channels.is_empty() {
        println!(
            "  blocked-channels:   {}",
            policy.blocked_channels.join(", ")
        );
    }
    if policy.allow_anaconda_defaults.unwrap_or(false) {
        println!("  anaconda defaults:  allowed");
    }
    if policy.locked {
        println!("  locked:             yes (index, conda mirror and trusted keys come from the locked policy only)");
        if policy.index_url.is_none() {
            println!("  warning:            locked without index-url: package sources are not pinned, only keys and the conda mirror");
        }
    }
    println!("from");
    match project {
        Some(p) => {
            println!("  project:   {}", p.root.join(project::PYPROJECT).display());
            if let Some(w) = &p.workspace {
                println!("  workspace: {}", w.root.join(project::PYPROJECT).display());
            }
        }
        None => println!("  project:   (not inside a project)"),
    }
    match &org {
        Some((path, _)) => println!("  org:       {}", path.display()),
        None => println!(
            "  org:       (no policy file; VIVAR_POLICY or {})",
            dirs::config()?.join("policy.toml").display()
        ),
    }
    if system.is_file() && org.as_ref().is_some_and(|(p, _)| *p != system) {
        println!("  system:    {}", system.display());
    }
    Ok(())
}

/// Policy checks that need the environment installed: licenses, and the
/// lockfile's hashes/sources when `require-hashes` is on.
/// The groups and extras a sync installs: the profile (a group, or an extra
/// declared as one) plus the extras asked for, none of which may exclude
/// another by `[tool.uv.conflicts]`.
fn selection<'a>(
    project: &Project,
    profile: Option<&'a str>,
    extras: &'a [String],
) -> Result<(Vec<&'a str>, Vec<&'a str>)> {
    let mut groups: Vec<&str> = Vec::new();
    let mut chosen: Vec<&str> = extras.iter().map(String::as_str).collect();
    if let Some(p) = profile {
        if project.profile_selector(p).is_group() {
            groups.push(p);
        } else {
            chosen.push(p);
        }
    }
    let selectors: Vec<project::Selector> = groups
        .iter()
        .map(|g| project::Selector::Group(g.to_string()))
        .chain(
            chosen
                .iter()
                .map(|e| project::Selector::Extra(project::normalize(e))),
        )
        .collect();
    if let Some((a, b)) = project.conflicting(&selectors) {
        bail!(
            "{} and {} exclude each other ([tool.uv.conflicts]); choose one",
            a.name(),
            b.name()
        );
    }
    Ok((groups, chosen))
}

fn after_install(project: &Project, policy: &project::Policy) -> Result<()> {
    check_hashes(project, policy)?;
    licenses::check(
        &project.venv_root().join(".venv"),
        policy.allow_licenses.as_deref(),
        &policy.license_exceptions,
    )
}

/// `check_hashes` on the lock a sync is about to install from, before any
/// artifact is fetched; nothing to check when there is no lock yet.
fn check_lock(project: &Project, policy: &project::Policy) -> Result<()> {
    if !project.venv_root().join(lock::LOCKFILE).is_file() {
        return Ok(());
    }
    check_hashes(project, policy)
}

fn check_hashes(project: &Project, policy: &project::Policy) -> Result<()> {
    if !policy.require_hashes && !policy.locked_index() {
        return Ok(());
    }
    let lock = lock::Lock::read(project.venv_root())?;
    policy.check_lock(Some(project), &lock)
}

/// Splits a task string into arguments, honouring single and double quotes.
fn split_command(task: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut pending = false;
    for c in task.chars() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), c) => cur.push(c),
            (None, '\'' | '"') => {
                quote = Some(c);
                pending = true;
            }
            (None, c) if c.is_whitespace() => {
                if !cur.is_empty() || pending {
                    out.push(std::mem::take(&mut cur));
                    pending = false;
                }
            }
            (None, c) => cur.push(c),
        }
    }
    if !cur.is_empty() || pending {
        out.push(cur);
    }
    out
}

/// uv when it is on PATH (resolution needs it), vivar's own installer
/// otherwise; `VIVAR_BACKEND=native` forces the latter.
fn backend_for(policy: &project::Policy, project: Option<&Project>) -> Box<dyn Backend> {
    let forced = std::env::var("VIVAR_BACKEND")
        .map(|v| v == "native")
        .unwrap_or(false);
    // A native (conda) prefix is vivar's own: uv does not know it. A locked
    // index is enforced by the native resolver and installer (every listing,
    // build requirement and artifact passes policy before it is fetched);
    // uv's own resolution cannot be held to that, so it is not used.
    let native_deps = project.is_some_and(nativedeps::declared);
    if !forced && !native_deps && !policy.locked_index() && backend::uv_available() {
        Box::new(UvBackend::new(policy))
    } else {
        Box::new(NativeBackend::new(policy))
    }
}

fn require(project: Option<Project>, cwd: &std::path::Path) -> Result<Project> {
    match project {
        Some(p) => Ok(p),
        None => Project::require(cwd),
    }
}

#[cfg(test)]
mod tests {
    use super::split_command;

    #[test]
    fn splits_tasks_like_a_shell() {
        assert_eq!(
            split_command("pytest -x tests/"),
            vec!["pytest", "-x", "tests/"]
        );
        assert_eq!(
            split_command("python -c 'print(\"hi there\")' \"\" done"),
            vec!["python", "-c", "print(\"hi there\")", "", "done"]
        );
        assert!(split_command("   ").is_empty());
    }
}
