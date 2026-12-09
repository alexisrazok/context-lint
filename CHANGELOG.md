# Changelog

## [0.2.1] - 2026-12-09

### Changed
- Added `authors`, `homepage`, and `publisher` metadata across `Cargo.toml` and `SKILL.md` manifests.

## [0.2.0] - 2026-12-04

### Added
- Per-agent startup budget breakdown (`per_agent`) and `--agent <all|claude|codex|gemini|cursor|copilot|antigravity>` filtering.
- Real `SKILL.md` frontmatter token estimation (`SKILL_FRONTMATTER`) and duplicate skill detection (`DUP_SKILL`).
- Literal credential scanning (`EXPOSED_SECRET`) across instructions, skills, and MCP configs with `agent-vault` guidance.
- Fuzzy near-duplicate rule detection (`NEAR_DUP_RULE`) using Jaccard similarity.
- `.contextlint.toml` configuration, inline `<!-- context-lint-disable -->` suppressions, `--fail-on`, `--format sarif`, and atomic `--fix` / `--dry-run` for `DUAL_ROOT_INSTRUCTIONS`.

### Fixed
- Canonical symlink deduplication, `BROKEN_SYMLINK` reporting, and circular symlink protection.
- JSONC comment/trailing-comma parsing, `disabled`/`enabled` MCP filtering, `~/.claude.json` project MCPs, and updated Gemini/Antigravity/Claude/Codex/Copilot discovery paths.
- Mixed-polarity clause splitting, `NEG_RE` prohibitions, scope-aware exclusive group checks, secret redaction in rule snippets and `INVALID_MCP_CONFIG` errors, and non-zero exit code for missing paths.

## [0.1.0] - 2026-11-27

### Added
- Initial Rust release of `context-lint`.
- Cross-platform discovery for project and global instruction files (`CLAUDE.md`, `AGENTS.md`, `GEMINI.md`, `.cursor/rules`, skills, and MCP configs).
- Startup token estimator, duplicate rule detector, polarity and exclusive-choice conflict detector, and global MCP schema bloat warnings.
- `--json`, `--strict`, `--no-global`, and `--max-tokens` flags.
- `skill/SKILL.md` for AI agent integration.
