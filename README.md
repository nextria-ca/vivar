# vivar

Fast, license-safe Python environment manager. One tool for Python versions,
virtual environments, dependencies, locking, and running, with **policy built in**
(package deny list, internal mirror, and a hard default of license-safe sources).

See [python_env_managers.md](python_env_managers.md) for the survey of existing tools it
draws on.

## Status

**Usable today, pre-1.0.** Every planned phase is implemented (projects, policy, polish,
the uv-free core, and native dependencies from conda-forge), tested on Linux, macOS and
Windows in CI (144 tests), and reviewed. Releases are tagged `v*`, starting with v0.1.0 (v0.1.1 adds the verified installs, dated bundles and GPU fit checks; v0.1.2 the locked policy, per-GPU checks and store garbage collection; v0.1.3 the agent skill and the policy audit checks; v0.1.4 standalone folders for Windows, wheels tagged for one Python 3 version, and `.tar.bz2` native packages);
see Install.

What works:

- **Projects and environments**: `init`, `add`, `remove`, `lock`, `sync`, `run`, `shell`,
  tasks, PEP 723 scripts, tools, workspaces, Python install/pin/uninstall, Jupyter kernels.
- **Portable bundles**: `pack`/`unpack` with checksums, `pack --target` for another
  machine, slim and zstd variants, `verify` on the destination (imports, native libs,
  CUDA driver and a real torch GPU check), `diff` between bundles.
- **Offline**: offline installer bundles (vivar + uv + Python), wheelhouse export from the
  lockfile, org policy delivered with the installer.
- **Policy**: deny list, mirror, license allowlist, hash and wheels-only requirements,
  telemetry/offline switches, org-wide policy file, OSV audit, machine-readable reports.
- **AI/GPU**: GPU detection, PyTorch index selection, machine profiles (`cpu`, `cu124`…)
  sharing one lockfile, CUDA-aware Docker export.
- **Rollout**: online installers, MSI/deb/rpm packages, self-upgrade with verified
  downloads, shell completions, `doctor`.
- **Coming from elsewhere**: `import` for requirements.txt, conda environments, Pipfiles
  and poetry projects; `check` for CI; SBOM export; delta and signed bundles.
- **Native dependencies**: `add --native gdal "cuda-toolkit 12.*"` solves conda-forge
  packages (and the Python itself) into `vivar-native.lock`, links them into `.venv` as a
  conda prefix that still works as a venv, and installs the PyPI packages into it. No
  conda, no rattler: vivar reads the sharded repodata, unpacks zstd and bzip2, solves and
  links on its own. Anaconda's commercial channels are refused unless policy says
  otherwise.

How it is built: everything is vivar's own code, with no runtime dependencies beyond
the OS. That includes the wheel installer, the index client, the dependency resolver,
the lockfile writer, and the Ed25519 signatures. When [`uv`](https://docs.astral.sh/uv/)
is on PATH, vivar still delegates resolution and installation to it (it is faster and
more battle-tested); without it, or with `VIVAR_BACKEND=native`, vivar does the same
work itself. Both write the same `uv.lock`. A vivar project is a plain, standards-based
Python project: `pyproject.toml` (PEP 621), `.python-version`, a normal `.venv`, and
`uv.lock`. Anyone without vivar can still use it with `uv` or `pip`.

Without uv, direct references (`pkg @ https://…/pkg.whl`, a `.tar.gz`, or
`git+https://…@rev#subdirectory=sub`) and packages that ship only a source distribution
are built by vivar's own PEP 517 driver and cached. Every form of `[tool.uv.sources]`
resolves natively: an index (per group, per extra, or under a marker, which forks the
lock), git (`rev`, `tag` or `branch`, with `subdirectory`), a URL, a local wheel or archive
(`path`), and a local project directory (built, or `editable`). Profiles
(`cpu` / `cu124` / `rocm6.2`) over dependency groups or extras, forks and workspaces
combine in one lock, and `vivar add ./dist/x.whl` or `vivar add -e ../lib` writes the
`path` source the way uv does. Nothing in the day-to-day flow needs uv, and CI runs the
whole suite on both backends. Out of scope by decision: model-weight management.

## Install

Prebuilt binaries for Linux (x86_64, arm64), macOS (Apple Silicon, Intel) and
Windows (x86_64, arm64) are attached to each [GitHub release](https://github.com/nextria-ca/vivar/releases).
The installers also install `uv`, which vivar drives under the hood, if it's missing.

```sh
# Linux / macOS
curl -LsSf https://raw.githubusercontent.com/nextria-ca/vivar/main/install.sh | sh
```

```powershell
# Windows (PowerShell)
irm https://raw.githubusercontent.com/nextria-ca/vivar/main/install.ps1 | iex
```

While the repository is private, GitHub won't serve those URLs anonymously. Log in
with the `gh` CLI once and use it to fetch the installer; it then downloads the
release through your account:

```sh
gh api repos/nextria-ca/vivar/contents/install.sh -H "Accept: application/vnd.github.raw" | sh
```

```powershell
gh api repos/nextria-ca/vivar/contents/install.ps1 -H "Accept: application/vnd.github.raw" | iex
```

Both installers take `VIVAR_VERSION`, `VIVAR_INSTALL_DIR`, `VIVAR_ARCHIVE`
(install from a local file or internal URL instead of GitHub) and `VIVAR_SKIP_UV`.

### Upgrading

```sh
vivar upgrade                      # latest release, through gh or curl + GITHUB_TOKEN
vivar upgrade --version v0.2.0
vivar upgrade --from vivar-offline-x86_64-unknown-linux-musl   # extracted bundle, archive, or URL
```

It swaps the running binary in place and leaves everything else alone.

### Offline install

Each release also carries `vivar-offline-<target>.tar.gz` / `.zip` bundles with
everything a machine without internet needs: vivar, uv and a CPython 3.12 runtime.
Copy one over (USB stick, file share), extract it, and run the installer inside it.
It touches nothing on the network:

```sh
tar -xzf vivar-offline-x86_64-unknown-linux-musl.tar.gz
sh vivar-offline-x86_64-unknown-linux-musl/install.sh
```

```powershell
Expand-Archive vivar-offline-x86_64-pc-windows-msvc.zip -DestinationPath .
powershell -ExecutionPolicy Bypass -File vivar-offline-x86_64-pc-windows-msvc\install.ps1
```

The bundle carries Python 3.12 and 3.13 (the list is one line in the release
workflow). The runtimes land in uv's managed-Python directory, so `vivar init` and
`vivar python list` find them right away. Drop a `policy.toml` next to the installer
before distributing the bundle and every machine gets the org policy too
(`VIVAR_POLICY_URL` does the same for the online installer). Packages come from one
of two places:

- **Whole environments**: `vivar pack` on a connected machine, `vivar unpack` on the
  offline one. The bundle includes the interpreter and needs nothing else.
- **A wheelhouse**: a directory of wheels. On a connected machine with the project,
  `vivar export wheelhouse --target linux-x86_64 --python 3.12` downloads the exact
  wheels `uv.lock` pins for that machine and checks each against the lock's hash. Copy
  the folder over, set `index-url` in `[tool.vivar.policy]` to it (absolute, or relative
  to the project), and vivar resolves from it alone, never PyPI.

From source, with a Rust toolchain: `cargo install --git https://github.com/nextria-ca/vivar`.

### IT rollout

Each release also carries a per-machine **MSI** (`vivar-<version>-<target>.msi`, adds
`C:\Program Files\vivar` to the system PATH; suitable for Intune or Group Policy) and
**.deb** / **.rpm** packages that install `/usr/bin/vivar`. uv and Python runtimes are
still fetched on first use, or come from an offline bundle.

### Proxies and private CAs

Downloads go through `curl` and `uv`; both honour `HTTPS_PROXY`/`HTTP_PROXY`/`NO_PROXY`.
For a corporate CA set `SSL_CERT_FILE=/path/to/ca-bundle.pem` once: curl, uv and
Python all read it (`VIVAR_CA_BUNDLE` overrides it for vivar's own downloads only).
`vivar doctor` shows what is in effect.

Release archives are checked against the release's `SHA256SUMS` by the installers and by
`vivar upgrade` (pin a version with `VIVAR_VERSION=v0.1.0`), and Python runtimes against
python-build-standalone's published checksums. The online installer also fetches `uv`
from its own installer when it is missing; `VIVAR_SKIP_UV=1` leaves that out, and the
offline bundle needs no network at all.

### Platforms

| | Linux | macOS | Windows |
|---|---|---|---|
| init / add / lock / sync / run / python | ✅ | ✅ | ✅ |
| activate scripts | sh/bash/zsh, PowerShell | sh/bash/zsh, PowerShell | cmd, PowerShell |
| pack / unpack | ✅ | ✅ | ✅ (`tar.exe` ships with Windows 10+) |
| verify | ✅ full | imports, CUDA, scripts (no `ldd` pass) | imports, CUDA (`nvcuda.dll`), scripts |

CI runs the full test suite on all three. A bundle only unpacks on the OS and
CPU architecture it was packed on.

## Use it from Claude Code or Codex

vivar ships a skill (the `SKILL.md` format both agents read) that teaches them the
commands, the policy rules and the bundle workflow, so "set up this project with
vivar", "bundle this for the air-gapped box" or "check the GPU setup" just work.
One command installs it for both:

```sh
vivar skill install            # ~/.claude/skills/vivar and ~/.codex/skills/vivar ($CODEX_HOME honoured)
vivar skill install --project  # into this repository (.claude/skills, .agents/skills), so teammates get it too
vivar skill show               # print it
```

The skill lives in [`skills/vivar/SKILL.md`](skills/vivar/SKILL.md) and is built into
the binary, so no checkout is needed. Without vivar on a machine yet, copying that one
folder into `~/.claude/skills/` or `~/.codex/skills/` does the same, and the skill
itself tells the agent how to install vivar.

## Quick start

```sh
mkdir my-app && cd my-app
vivar init --python 3.12        # pyproject.toml, .python-version, .venv, uv.lock; nothing else
vivar add numpy "pandas>=2"     # checked against policy, then added + installed
vivar add --group dev pytest    # dependency groups
vivar run python app.py         # runs in the project env; no activation
vivar run pytest
vivar remove pandas
vivar lock                      # re-resolve and write the lockfile
vivar sync                      # make .venv match the lockfile exactly
vivar python install 3.13       # prebuilt standalone Python, no compiling
vivar python list               # --all adds what can be downloaded
```

More, all from the same binary:

```sh
vivar import requirements.txt   # or environment.yml, Pipfile, poetry pyproject.toml: new project or add to this one
vivar check                     # CI in one command: policy, lock freshness, hashes, licenses, audit, verify (--json)
vivar shell                     # an interactive shell with the env activated
vivar run test                  # a [tool.vivar.scripts] task; extra args are appended
vivar run tool.py               # a PEP 723 script: its inline deps get a cached env of their own
vivar tool run ruff check .     # tools in isolated envs (pipx-style); `tool install` links them into ~/.local/bin
vivar tree                      # dependency tree from the lockfile (--json for tools)
vivar why urllib3               # every chain that pulls a package in (--json)
vivar outdated                  # what a re-resolve would upgrade (--json)
vivar upgrade-deps [pkg…]       # upgrade within the declared constraints, then sync
vivar licenses                  # every installed package with its license
vivar audit                     # known vulnerabilities (OSV) for the locked packages
vivar build                     # sdist + wheel into dist/
vivar publish                   # upload dist/ to PyPI or an internal index (--repository-url, VIVAR_PUBLISH_TOKEN)
vivar export docker             # a Dockerfile that installs exactly what uv.lock pins
vivar export requirements       # pinned, hashed requirements.txt for pip-only consumers
vivar export wheelhouse --target windows-x86_64 --python 3.12   # the lock's wheels, for offline installs
vivar policy                    # the effective policy and which file each rule came from
vivar add torch                 # picks the PyTorch build for this machine's GPU (--cuda 12.4 / cpu / rocm6.2 / none)
vivar profile add cu124 torch torchvision   # a machine variant; `profile add cpu torch` another, same lockfile
vivar sync --profile auto       # install the profile that fits this machine's GPU
vivar sync --extra viz          # also install an extra of the project (profiles can be extras too)
vivar add ./dist/x.whl ../lib   # local wheels, archives and project dirs become `path` sources (-e: editable)
vivar add --native gdal "cuda-toolkit 12.*"   # conda-forge packages; .venv becomes a conda prefix with its own Python
vivar remove --native gdal
vivar pack --target linux-x86_64 --python 3.12   # a bundle for another machine, built here
vivar pack --zstd --use-host-cuda               # faster compression; leave CUDA libs to the target
vivar kernel install            # register .venv as a Jupyter kernel (needs ipykernel)
vivar run --env-file .env train.py
vivar python pin 3.13           # repin the project and rebuild .venv on it
vivar verify app-linux-x86_64.tar.gz        # a bundle for another machine, checked without running it
vivar diff a.tar.gz b.tar.gz    # what changed between two bundles
vivar diff --patch a.tar.gz b.tar.gz        # a delta archive; `vivar unpack --apply delta.tar.gz <unpacked-a>` upgrades in place
vivar unpack --dedupe-with ./other b.tar.gz # hard-link files identical to an already unpacked bundle
vivar unpack --not-before 2026-10-30 b.tar.gz   # refuse an older bundle, however valid its signature
vivar verify --min-vram 48      # also fail when a GPU has less than that free; every GPU's kernels are checked too
vivar key generate && vivar pack --sign     # sign bundles (Ed25519); `unpack --require-signature` or policy enforces it
vivar export sbom --format spdx # CycloneDX (default) or SPDX bill of materials from the lock
vivar doctor                    # what's installed, configured, broken
vivar env list / vivar clean    # what vivar keeps on disk; drop script envs, caches and unlinked store entries (`--store`: the whole store)
vivar completions zsh           # shell completion (bash, zsh, fish, powershell, elvish); installers set it up
vivar man ~/.local/share/man/man1   # man pages, one per subcommand (packages and archives ship them)
vivar upgrade                   # vivar itself (`--check` only reports)
```

`audit`, `licenses`, `verify` and `policy` take `--json` for CI and compliance tooling.

### GPUs

`vivar doctor` reports the accelerator (NVIDIA driver and the CUDA version it
supports, VRAM, compute capability; ROCm; Apple Silicon). `vivar add torch` uses that
to route torch, torchvision and torchaudio to the matching PyTorch index: the newest
CUDA build the driver can run, ROCm on AMD, the CPU index on a Linux box without a GPU
(PyPI's Linux wheels drag in 2+ GB of CUDA libraries), and PyPI's own wheels on macOS
and Windows. `--cuda 12.4`, `--cuda cpu`, `--cuda rocm6.2` override it; `--cuda none`
leaves PyPI alone.

**Profiles** are machine variants of one project that share a lockfile:
`vivar profile add cu124 torch torchvision` and `vivar profile add cpu torch` create
mutually exclusive dependency groups routed to the right indexes, and
`vivar sync --profile auto` installs the one that fits the current machine. `pack`
bundles the profile `.venv` was last synced with (`--profile` overrides).

`vivar verify` goes beyond the driver check when torch is installed: it runs a matmul
on the GPU (or MPS), reports cuDNN and NCCL, and compares the driver's CUDA version
with the one the packages were built for (major mismatch is an error, minor is a
warning: NVIDIA's minor-version compatibility usually covers it).

**Cross-target bundles.** `vivar pack --target linux-x86_64` builds a bundle for a
Linux or macOS machine from any Linux or macOS host: the target's Python build is
downloaded, the lock's wheels are laid out for it, and the venv is assembled by hand.
Nothing from the target is executed, so wheels only (`require-wheels` enforces that
at add time). Windows bundles can be built from Linux or macOS too: they get vivar's
own layout (the bundled Python's venv launchers and `.cmd` shims). `--zstd` compresses multi-GB
environments several times faster (the unpacking machine needs zstd too);
`--use-host-cuda` leaves out the NVIDIA libraries from `nvidia-*` wheels when the
target provides CUDA itself.

**Standalone folders.** `vivar pack --target windows-x86_64 --standalone` makes one plain
folder instead of an archive with a `.venv`: Python at its root, the locked packages in
that Python's own `Lib\site-packages`, console scripts as `.cmd` files in `Scripts` that
find `python.exe` one directory up. It runs from wherever it is copied to. There is no unpack
command, no file is rewritten on the other machine and nothing there needs vivar, so
executables can be signed once, where the folder is built. `-o name.tar` writes it as an
uncompressed tar. Name the Python with its python-build-standalone release
(`--python 3.12.16+20261215`) and the same vivar gives the same files from the same
project files and profile. Two packages that ship the same file with different content
stop the build, unless one of them is named in `[tool.vivar] standalone-replaces`: its
files then win. The user's own site-packages folder is
taken off the path at start; set `PYTHONNOUSERSITE=1` where not even its `.pth` files may run. Windows
targets only; build from Linux, macOS or Windows.

Policy for ML boxes is cooperative, not a sandbox: `telemetry = "off"` and
`network = "offline"` set the environment variables that well-behaved libraries honour
(Hugging Face, uv, pip, and friends); a process that ignores them can still reach the
network. For a hard guarantee, run the environment on a host that has none.
`telemetry = "off"` silences Hugging Face, Gradio, Weights & Biases and friends;
`network = "offline"` puts them in offline mode; `require-wheels = true` refuses
source distributions. Private
registries take `VIVAR_INDEX_TOKEN` or `VIVAR_INDEX_USERNAME`/`VIVAR_INDEX_PASSWORD`
(or a `~/.netrc` entry). `export docker` uses an `nvidia/cuda` base image when the
lock contains CUDA packages.
`vivar run` prints a one-line note when `uv.lock` changed since the last sync.
Activate scripts exist for sh/bash/zsh, fish, csh/tcsh, PowerShell and cmd.

Tasks live in `pyproject.toml`:

```toml
[tool.vivar.scripts]
test = "pytest -x"
lint = "ruff check ."
```

Workspaces (`[tool.uv.workspace]`) work as in uv: members share the root `.venv`
and inherit the root's policy.

Commands can be run from any subdirectory of the project. `vivar run` keeps
relative paths relative to where you ran it.

## Moving an environment to another machine

A venv is not portable on its own: it hardcodes absolute paths and depends on a
Python install outside itself. `vivar pack` fixes both.

```sh
vivar pack                                   # on machine A -> my-app-linux-x86_64.tar.gz (~35 MB)
scp my-app-linux-x86_64.tar.gz machine-b:
vivar unpack my-app-linux-x86_64.tar.gz      # on machine B -> ./my-app-linux-x86_64/
source my-app-linux-x86_64/.venv/bin/activate
```

**Deltas.** `vivar diff --patch old.tar.gz new.tar.gz` writes an archive holding only
the files that changed (plus the new manifest and checksums). On the other machine,
`vivar unpack --apply delta.tar.gz <dir>` upgrades the unpacked old bundle in place,
refuses to apply onto anything but the exact base, and re-verifies every checksum
afterwards. A torch upgrade travels as megabytes instead of gigabytes.

**Signed bundles.** `vivar key generate` creates an Ed25519 signing key (`bundle.key`,
private, or `VIVAR_BUNDLE_KEY`) and its public key (`bundle.pub`) in the config directory;
`vivar key show` prints the public key. `pack --sign` signs the checksum list and the
inventory of everything else in the bundle (launchers, activate scripts, the manifest).
Machines that unpack trust public keys from `trusted-keys = ["<hex>"]` in policy (the
org policy file is the natural place), `VIVAR_TRUSTED_KEYS`, their own `bundle.pub`, or
their own signing key; under a `locked` policy, from that policy's `trusted-keys` only.
`unpack --require-signature`, or `require-signed-bundles = true` in policy, refuses
bundles that aren't signed by a trusted key. The private key never leaves the machine
that packs.

**Dedupe.** `unpack --dedupe-with <other-unpacked-bundle>` hard-links every file that is
byte-identical (per both checksum lists) instead of storing it twice. Same filesystem
only; it stops quietly otherwise.

Every bundle carries a SHA-256 list of its files. `unpack` refuses an archive whose
contents don't match it, and `vivar verify` on an unpacked bundle reports any file
changed since packing. `vivar diff` compares two bundles' Python, platform and packages.

The archive holds the synced `.venv`, `pyproject.toml`, `uv.lock`,
`.python-version`, and the exact standalone Python the venv uses, minus
everything a frozen environment doesn't need: bytecode and tool caches, uv's venv
marker files, and the runtime's own test suite, pip/ensurepip, IDLE and Tk demos. `unpack` extracts it and rewrites
the paths in `pyvenv.cfg`, the interpreter symlinks, console-script shebangs,
and the activate scripts to the new location. On Windows the `.exe` launchers
embed the interpreter path in a resource; `unpack` patches it to a relative
path, which makes them location-independent from then on. Machine B needs neither `uv` nor
network, only `tar` and the same OS and CPU architecture (`unpack` refuses a
mismatch). It uses `tar.gz` rather than `.zip` because zip drops the symlinks
and executable bits a venv relies on.

## Native dependencies (conda-forge)

```sh
vivar add --native gdal ffmpeg "cuda-toolkit 12.*"
vivar add rasterio                 # PyPI packages go into the same environment
vivar run python -c "from osgeo import gdal"
```

`[tool.vivar] native-dependencies` holds the conda match specs; `vivar lock` solves them
(plus `python` at the project's pinned series) against the channels in
`[tool.vivar] channels` (conda-forge by default) for every platform in
`[tool.vivar] platforms` (this machine by default) and writes `vivar-native.lock` beside
`uv.lock`. `vivar sync` then links the packages into `.venv`, which becomes a conda prefix
with its own Python: `conda-meta/` records every package, `pyvenv.cfg` and the activate
scripts make it a venv as far as `run`, IDEs and the PyPI installer are concerned, and
Python packages the native solve brings (numpy from conda-forge, say) satisfy the PyPI
requirements without a second copy. A project with native dependencies always uses
vivar's own resolver and installer; `pack` and `unpack` carry the prefix whole and rewrite
its embedded paths (text and binary) on the other machine; `licenses`, `check` and
`export sbom` cover the native packages too (`pkg:conda/…` purls).

Channels are named (`conda-forge`) or given as URLs; `conda-url` in policy points names at
an internal mirror (Artifactory, Nexus, prefix.dev). Anaconda's `defaults`/`main` and
`repo.anaconda.com` are refused unless policy sets `allow-anaconda-defaults = true`;
`blocked-channels` adds more. The deny list and the license allowlist apply to native
packages as they do to PyPI ones. Repodata comes in shards (one per package, cached
under `~/.cache/vivar/conda`, `VIVAR_CONDA_TTL` for the index), with the whole
`repodata.json` as the fallback for mirrors without shards. `CONDA_OVERRIDE_GLIBC`,
`CONDA_OVERRIDE_CUDA` and friends set the virtual packages for another machine.

With `[tool.vivar] native-python = false` the native packages come without a Python of
their own and are laid over the standalone Python of `pack --target … --standalone`
(DLLs and tools such as tesseract beside wheels from PyPI). The folder's Python adds
`Library\bin` to `PATH` and to the DLL search when it starts, and sets the variables of
`[tool.vivar.standalone-env]` (`TESSDATA_PREFIX = "{root}/share/tessdata"`, `{root}` being
the folder): conda's activate scripts are not run. Such a project is locked and
packed, not synced; uv, when it is there, locks its wheels (not under a locked index or
`VIVAR_BACKEND=native`). To change it, edit `pyproject.toml` and run `vivar lock`. Python packages come from the
index, not from conda-forge.

Not yet: `pack --target` of a native environment without `--standalone` (pack it where it
is synced).

## Verifying an environment works on this machine

```sh
vivar verify            # current project
vivar verify ./my-app   # an unpacked bundle, or a .venv directly
```

`verify` runs inside the environment's own Python, so it needs no `uv` and works
on an unpacked bundle. Given a bundle archive, or a bundle built for another
platform (`vivar verify --static` forces it), it checks what the files alone can
tell: integrity against the checksum lists, the interpreter and venv layout for that
platform, every package's wheel tags and compiled extensions against it, and where
the launchers point. The import, library and GPU checks still happen on the target.
Run on this machine, it exits non-zero if anything is broken:

- **Imports**: every top-level module of every installed package is imported in
  an isolated child process. A wheel built against a library the host lacks
  fails here with the loader's message, e.g. `libcudart.so.12: cannot open shared object file`.
  Crashes and hangs are contained and reported per package.
- **Native libraries** (Linux): every extension module in site-packages is run
  through `ldd`; a needed library that exists neither on the system nor inside
  the environment is an error.
- **CUDA**: if the environment contains CUDA packages (`nvidia-*` or anything
  linked against the CUDA runtime), the host must have a working NVIDIA driver
  and at least one GPU. Missing driver is an error; `--allow-missing-gpu`
  downgrades it to a warning for CPU-only CI.
- **torch on every GPU**: a matmul and an elementwise kernel run on each CUDA
  device and are checked against the CPU. A GPU the wheel carries no compiled
  kernels for is an error; one it only has PTX for (a newer card, JIT-compiled
  on first use) is a warning. `--min-vram <GB>` fails when a device has less
  than that *free*, and reports installed and free memory for each.
- **Scripts**: console scripts whose shebang points at an interpreter that no
  longer exists (a venv copied by hand instead of `vivar unpack`).

`--verbose` also lists what passed. `VIVAR_CUDA_LIB` overrides the driver
library name if yours isn't `libcuda.so.1`.

## Configuration

Everything lives in `pyproject.toml`. `vivar init` writes only an empty deny list;
settings for later phases (channels, licenses) appear when they do something.

```toml
[tool.vivar.policy]
deny = []                         # packages vivar refuses to add, lock, sync, or run with
# index-url = "https://pypi.internal.example/simple"   # internal mirror instead of PyPI, or a wheelhouse directory
```

### Policy behaviour

- **`deny`**: names are matched after PEP 503 normalisation, so `Requests`,
  `requests` and `REQUESTS` are the same package. `vivar add` refuses denied
  packages up front. `vivar lock`, `sync` and `run` also check every dependency
  declared in `pyproject.toml` (`[project] dependencies`, optional dependencies,
  and dependency groups), so hand-editing the file doesn't bypass the policy.
- **`index-url`**: when set, all resolution goes through that index instead of PyPI. A
  local directory of wheels works too and is then the only source (see Offline install).
- **`allow-licenses`**: SPDX identifiers (e.g. `["MIT", "Apache-2.0", "BSD-3-Clause"]`).
  After every install, each package's declared license (`License-Expression`, else its
  classifiers) must satisfy the list; `OR` needs one side allowed, `AND` needs both. A
  package that fails, or declares nothing, fails the command, and `vivar add` rolls the
  addition back. `license-exceptions = ["name"]` waives it per package.
- **`require-hashes = true`**: every locked package must be a hashed artifact from a
  registry, and from `index-url` when one is set. Git, URL and path sources are refused.

An **org-wide policy** applies on top of every project: `VIVAR_POLICY=/path/policy.toml`,
else `~/.config/vivar/policy.toml` (`%APPDATA%\vivar\policy.toml` on Windows), and
always the machine's `/etc/vivar/policy.toml` (`%ProgramData%\vivar\policy.toml`),
which no environment variable replaces. Same keys under a `[policy]` table. Deny lists
add up, `require-hashes` sticks, license allowlists intersect, and a project may still
point `index-url` at a wheelhouse. `locked = true` in a policy an administrator
installs makes its `index-url`, `conda-url`, `allow-anaconda-defaults` and
`trusted-keys` the only ones: a project may not declare another `[[tool.uv.index]]`
or route packages to git or a URL in `[tool.uv.sources]` (local paths are fine), direct
references (`pkg @ https://...`) are refused wherever they are written (build
requirements included), every lock is checked before anything is installed from it (its
artifacts must come from the index's host, pypi.org's files host, or `artifact-hosts =
["cdn.example"]`), resolution and installs go through vivar's own resolver rather than
uv (so build requirements and every listing pass policy before anything is fetched),
PyTorch is not routed to download.pytorch.org, a wheelhouse never falls back to
downloads, channel URLs must live under the conda mirror, and the verifier ignores `VIVAR_TRUSTED_KEYS` and the machine's own
key. The machine-wide file's location comes from the OS, not from `%ProgramData%`.
Ship it inside the offline bundle or by configuration management; `vivar doctor`
and `vivar policy` show which files are in effect, `policy --json` prints every rule
(including `locked`, `artifact-hosts`, `conda-url` and `blocked-channels`) for audits,
and `doctor` fails when the system policy file or its directory is not root-owned or is
writable by others (a locked policy anyone can edit locks nothing). `locked` without an
`index-url` pins keys and the conda mirror only; both commands say so.
- Policy is read from the nearest `pyproject.toml` above the current directory.

Existing `[tool.vivar]` sections are never overwritten by `vivar init`.

## Footprint

Three direct dependencies (`clap` with minimal features, `toml_edit`, `anyhow`),
a release build under 1 MB, and no runtime beyond the OS (`curl`, `tar`, `git` for
git references) and, optionally, the `uv` binary it drives. The native installer
unpacks each wheel once into `~/.cache/vivar/unpacked/<sha256 prefix>/` (16 hex digits,
so paths stay short on Windows) and hard-links its files into every environment
(`VIVAR_LINK_MODE=copy` turns that off), so ten environments with torch cost one torch
on disk; the linked files are read-only on Unix, since an edit in one environment would
be an edit in all. `vivar env list` shows the store and how much of it no environment
links any more; `vivar clean` removes those entries (on Windows, where link counts
aren't cheap to read, the whole store) along with downloaded wheels and build caches,
and environments keep their files either way. `vivar init` creates no sample code,
README, or git repo.

## Development

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test            # unit tests + end-to-end tests (need `uv` on PATH and network on first run)
VIVAR_BACKEND=native cargo test --test cli -- --include-ignored   # the same suite on the in-house backend (CI runs both)
```

Regenerate the license inventory after changing dependencies:

```sh
cargo metadata --format-version 1 > /tmp/meta.json
python3 scripts/licenses.py /tmp/meta.json > THIRD_PARTY_LICENSES.md
```

Layout:

- `src/main.rs`: CLI (clap) and command wiring.
- `src/project.rs`: project discovery, `[tool.vivar]` defaults, policy parsing and checks.
- `src/backend.rs`: the `Backend` trait and the phase 0 `UvBackend`.
- `src/native.rs`, `src/resolve.rs`, `src/install.rs`, `src/index.rs`, `src/pep.rs`, `src/zip.rs`: the uv-free backend.
- `src/publish.rs`: `publish`, the legacy upload API through curl.
- `src/nativedeps.rs`, `src/condaindex.rs`, `src/condasolve.rs`, `src/condalink.rs`, `src/condaspec.rs`,
  `src/zstd.rs`, `src/bzip2.rs`, `src/msgpack.rs`, `src/tar.rs`: native dependencies from conda channels.
- `src/bundle.rs`: `pack`/`unpack` portable bundles (shells out to `tar`).
- `src/verify.rs` + `src/verify.py`: `verify`, a Python driver run by the env's own interpreter.
- `tests/cli.rs`: end-to-end tests against the built binary.

## License

vivar is released under the [Apache License 2.0](LICENSE). Licenses of the Rust
crates it is built from are listed in [THIRD_PARTY_LICENSES.md](THIRD_PARTY_LICENSES.md).
