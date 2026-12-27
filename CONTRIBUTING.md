# Contributing to agy-ptc

Thank you for contributing! Please keep changes minimal, well-tested, and aligned with existing
architecture guards.

## Prerequisites

- **OS**: Windows 10 or Windows 11
- **Rust**: stable toolchain (Edition 2024) with `rustfmt` and `clippy`
- **Node.js**: 24+
- **PowerShell**: 7+ (`pwsh`)
- **Git for Windows**: required for `bash()` helper tests and git-based checks
- **ripgrep (`rg`)**: required when running the full test suite with `AGY_PTC_TEST_REQUIRE_ALL=1`

## Local Development & Verification

### Node.js Runtime (`runtime/`)

The runtime source in `runtime/src/` is bundled into the committed single-file artifact
`plugin/bin/agy-ptc-runtime.cjs` via `runtime/build.cjs`.

```powershell
# Verify committed bundle matches runtime/src/, build.cjs, and package.json
cd runtime
npm run check

# After editing runtime/src/, runtime/build.cjs, or runtime/package.json:
npm ci        # only needed when rebuilding with esbuild
npm run build
npm run check
```

> **Note**: `runtime/build.cjs` computes `source-hash` over `runtime/src/*`, `runtime/build.cjs`,
> and `runtime/package.json` (normalized to LF). Whenever any of those files changes, rebuild and
> commit the updated `plugin/bin/agy-ptc-runtime.cjs`.

### Rust Supervisor & Tests

Run from the repository root:

```powershell
cargo fmt --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked
```

By default, only protocol-contract integration tests run against both `server/discover` and
`initialize` handshakes (`Handshake::ALL`), while remaining business cases run `server/discover`
via `Handshake::matrix()`. Set `AGY_PTC_TEST_ALL_HANDSHAKES=1` to expand all `Handshake::matrix()`
call sites across the full dual-handshake matrix:

```powershell
$env:AGY_PTC_TEST_ALL_HANDSHAKES = '1'
cargo test --locked
```

### Packaging & Self-Check

```powershell
pwsh -File package.ps1
.\plugin\bin\agy-ptc.exe doctor
```

## Architecture & Repository Guards

Several automated tests enforce structural invariants. Update the corresponding source of truth
together whenever a guarded contract changes:

1. **Module dependency direction**:
   Follow [docs/adr/0001-module-dependency-direction.md](docs/adr/0001-module-dependency-direction.md)
   (`main` → `mcp`, `doctor` → `supervisor` → `output` → `config`; `stats` → `config`, used by
   `mcp` and `main`). Enforced by `tests/it/architecture.rs`.
2. **MCP tool snapshot**:
   `tests/it/plugin_delivery.rs` checks the exact `tools/list` output (names, descriptions, and
   `inputSchema`) against `tests/snapshots/tools_list.json`. Only update the snapshot when a
   tool-surface change is intentionally reviewed and approved.
3. **Document / constant consistency (`doc_facts`)**:
   Unit tests using `src/config/doc_facts.rs` verify that key numeric defaults and limits in
   `README.md`, `README.zh-CN.md`, `plugin/INSTALL.md`, and `plugin/rules/AGENTS.md` (such as
   timeout and output-budget constants) match the Rust constants.
4. **Runtime bundle consistency**:
   `tests/it/runtime_bundle.rs` runs `runtime/build.cjs --check` to ensure the committed
   `plugin/bin/agy-ptc-runtime.cjs` matches its source hash.
5. **Plugin install manifest**:
   `tests/it/plugin_delivery.rs` asserts that `$installFiles` in `package.ps1` and `install.ps1` matches
   `git ls-files plugin` plus `bin/agy-ptc.exe`.

## Pull Request Guidelines

- Keep PRs focused on a single concern and avoid unrelated formatting or refactors.
- Run the verification commands above before opening a PR (`fmt`, `clippy`, `runtime check`,
  `cargo test --locked`, and `package.ps1` / `doctor` when relevant).
- Update `docs/adr/`, `tests/snapshots/tools_list.json`, or `README.md` / `plugin/rules/AGENTS.md`
  in the same PR when touching guarded contracts.
- Complete the checklist in `.github/PULL_REQUEST_TEMPLATE.md`.
- For security issues, do **not** open a public PR or issue — see [SECURITY.md](SECURITY.md).
