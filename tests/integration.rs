#[path = "../src/analyzer.rs"]
mod analyzer;

use analyzer::{analyze_context, discover_context_files, estimate_tokens};
use std::fs;
use tempfile::TempDir;

#[test]
fn detects_conflicts_duplicates_and_mcp_bloat() {
    let proj = TempDir::new().unwrap();
    let home = TempDir::new().unwrap();

    fs::write(
        proj.path().join("CLAUDE.md"),
        "- Always use pnpm for package management.\n- Never commit .env files.\n",
    )
    .unwrap();
    fs::write(
        proj.path().join("AGENTS.md"),
        "- Always use npm for package management.\n- Never commit .env files.\n",
    )
    .unwrap();

    let gemini_cfg = home.path().join(".gemini").join("config");
    fs::create_dir_all(&gemini_cfg).unwrap();
    fs::write(
        gemini_cfg.join("mcp_config.json"),
        r#"{"mcpServers":{"github":{"command":"npx","args":[]}}}"#,
    )
    .unwrap();

    let files = discover_context_files(proj.path(), true, Some(home.path()));
    let report = analyze_context(&files, 400, 1500);
    let codes: Vec<&str> = report.findings.iter().map(|f| f.code.as_str()).collect();

    assert!(codes.contains(&"DUAL_ROOT_INSTRUCTIONS"));
    assert!(codes.contains(&"CONFLICT_PACKAGE_MANAGER"));
    assert!(codes.contains(&"DUP_RULE"));
    assert!(codes.contains(&"HEAVY_GLOBAL_MCP"));
    assert!(report.summary.est_mcp_schema_tokens >= 4500);
}

#[test]
fn detects_polarity_conflict() {
    let proj = TempDir::new().unwrap();
    fs::write(
        proj.path().join("CLAUDE.md"),
        "- Always run unit tests before commit.\n",
    )
    .unwrap();
    fs::write(
        proj.path().join("GEMINI.md"),
        "- Never run unit tests before commit.\n",
    )
    .unwrap();

    let files = discover_context_files(proj.path(), false, None);
    let report = analyze_context(&files, 400, 1500);
    let codes: Vec<&str> = report.findings.iter().map(|f| f.code.as_str()).collect();
    assert!(codes.contains(&"CONFLICT_POLARITY"));
}

#[test]
fn ignores_code_blocks_and_handles_bloat_thresholds() {
    let proj = TempDir::new().unwrap();
    let big_body = "Always write clean code.\n".repeat(250);
    fs::write(
        proj.path().join("CLAUDE.md"),
        format!("```bash\n# Never run this\n```\n{}", big_body),
    )
    .unwrap();

    let files = discover_context_files(proj.path(), false, None);
    let report = analyze_context(&files, 100, 300);
    let codes: Vec<&str> = report.findings.iter().map(|f| f.code.as_str()).collect();
    assert!(codes.contains(&"BLOAT_ERR"));
    assert!(!codes.contains(&"CONFLICT_POLARITY"));
    assert!(estimate_tokens(&big_body) > 300);
}

#[cfg(unix)]
#[test]
fn symlink_deduplicates_tokens_and_avoids_dup_rule() {
    use std::os::unix::fs::symlink;

    let proj = TempDir::new().unwrap();
    let claude = proj.path().join("CLAUDE.md");
    let agents = proj.path().join("AGENTS.md");
    fs::write(&claude, "- Always run unit tests before commit.\n").unwrap();
    symlink(&claude, &agents).unwrap();

    let files = discover_context_files(proj.path(), false, None);
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].aliases.len(), 1);

    let report = analyze_context(&files, 400, 1500);
    let codes: Vec<&str> = report.findings.iter().map(|f| f.code.as_str()).collect();
    assert!(!codes.contains(&"DUP_RULE"));
    assert!(!codes.contains(&"DUAL_ROOT_INSTRUCTIONS"));
    assert_eq!(report.summary.instruction_files, 1);
    assert_eq!(
        report.summary.est_instruction_tokens,
        estimate_tokens("- Always run unit tests before commit.\n")
    );
}

#[cfg(unix)]
#[test]
fn broken_symlink_emits_finding() {
    use std::os::unix::fs::symlink;

    let proj = TempDir::new().unwrap();
    symlink(proj.path().join("missing.md"), proj.path().join("AGENTS.md")).unwrap();

    let files = discover_context_files(proj.path(), false, None);
    let report = analyze_context(&files, 400, 1500);
    let codes: Vec<&str> = report.findings.iter().map(|f| f.code.as_str()).collect();
    assert!(codes.contains(&"BROKEN_SYMLINK"));
    assert_eq!(report.summary.instruction_files, 0);
}

#[test]
fn parses_jsonc_and_warns_on_invalid_mcp_config() {
    let proj = TempDir::new().unwrap();
    fs::write(
        proj.path().join(".mcp.json"),
        r#"{
            // Line comment with https://example.com
            "mcpServers": {
                "linear": {
                    /* block comment */
                    "command": "npx",
                    "url": "https://example.com/mcp",
                },
            },
        }"#,
    )
    .unwrap();
    fs::create_dir_all(proj.path().join(".cursor")).unwrap();
    fs::write(proj.path().join(".cursor").join("mcp.json"), "{ invalid json").unwrap();

    let files = discover_context_files(proj.path(), false, None);
    let report = analyze_context(&files, 400, 1500);
    let codes: Vec<&str> = report.findings.iter().map(|f| f.code.as_str()).collect();
    assert_eq!(report.mcp_servers.len(), 1);
    assert_eq!(report.mcp_servers[0].server, "linear");
    assert!(codes.contains(&"INVALID_MCP_CONFIG"));
}

#[test]
fn ignores_disabled_mcps_and_reads_claude_project_mcps() {
    let proj = TempDir::new().unwrap();
    let home = TempDir::new().unwrap();

    fs::write(
        proj.path().join(".mcp.json"),
        r#"{
            "mcpServers": {
                "active-proj": {"command": "node"},
                "disabled-by-flag": {"command": "node", "disabled": true},
                "disabled-by-list": {"command": "node"}
            }
        }"#,
    )
    .unwrap();

    let codex_dir = home.path().join(".codex");
    fs::create_dir_all(&codex_dir).unwrap();
    fs::write(
        codex_dir.join("config.toml"),
        "[mcp_servers.codex_enabled]\ncommand = \"npx\"\n\n[mcp_servers.codex_disabled]\ncommand = \"npx\"\nenabled = false\n",
    )
    .unwrap();

    let proj_key = proj.path().to_string_lossy().into_owned();
    let claude_json = format!(
        r#"{{
            "projects": {{
                "{}": {{
                    "mcpServers": {{
                        "proj-from-claude": {{"command": "npx"}}
                    }},
                    "disabledMcpjsonServers": ["disabled-by-list"]
                }}
            }}
        }}"#,
        proj_key.replace('\\', "\\\\")
    );
    fs::write(home.path().join(".claude.json"), claude_json).unwrap();

    let files = discover_context_files(proj.path(), true, Some(home.path()));
    let report = analyze_context(&files, 400, 1500);
    let names: Vec<&str> = report.mcp_servers.iter().map(|m| m.server.as_str()).collect();
    assert!(names.contains(&"active-proj"));
    assert!(names.contains(&"codex_enabled"));
    assert!(names.contains(&"proj-from-claude"));
    assert!(!names.contains(&"disabled-by-flag"));
    assert!(!names.contains(&"disabled-by-list"));
    assert!(!names.contains(&"codex_disabled"));
}

#[test]
fn detects_mixed_polarity_conflict_and_same_file_polarity_conflict() {
    let proj = TempDir::new().unwrap();
    fs::write(
        proj.path().join("CLAUDE.md"),
        "- Use pnpm, never npm.\n- Must run integration tests before release.\n- Forbid run integration tests before release.\n",
    )
    .unwrap();
    fs::write(proj.path().join("GEMINI.md"), "- Use npm.\n").unwrap();

    let files = discover_context_files(proj.path(), false, None);
    let report = analyze_context(&files, 400, 1500);
    let codes: Vec<&str> = report.findings.iter().map(|f| f.code.as_str()).collect();
    assert!(codes.contains(&"CONFLICT_PACKAGE_MANAGER"));
    assert!(codes.contains(&"CONFLICT_POLARITY"));
}

#[test]
fn avoids_exclusive_group_false_positives_by_scope() {
    let proj = TempDir::new().unwrap();
    fs::write(
        proj.path().join("CLAUDE.md"),
        "- Always respond in Spanish.\n- Always write code comments in English.\n- Use 2 spaces in YAML.\n- Use tabs in Makefiles.\n- Always run npm audit before release.\n- Always use pnpm for dependencies.\n",
    )
    .unwrap();

    let files = discover_context_files(proj.path(), false, None);
    let report = analyze_context(&files, 400, 1500);
    let codes: Vec<&str> = report.findings.iter().map(|f| f.code.as_str()).collect();
    assert!(!codes.contains(&"CONFLICT_RESPONSE_LANGUAGE"));
    assert!(!codes.contains(&"CONFLICT_INDENTATION"));
    assert!(!codes.contains(&"CONFLICT_PACKAGE_MANAGER"));
}

#[test]
fn ignores_mdc_frontmatter_tilde_fences_and_indented_code_and_filters_cursor_rules() {
    let proj = TempDir::new().unwrap();
    let rules_sub = proj.path().join(".cursor").join("rules").join("nested");
    fs::create_dir_all(&rules_sub).unwrap();

    fs::write(
        proj.path().join(".cursor").join("rules").join(".DS_Store"),
        "Always use npm",
    )
    .unwrap();
    fs::write(
        rules_sub.join("style.mdc"),
        "---\ndescription: Never run unit tests before commit\nalwaysApply: true\n---\n\n~~~bash\nNever run unit tests before commit.\n~~~\n\n    never_run_unit_tests_before_commit();\n\n- Always run unit tests before commit.\n",
    )
    .unwrap();
    fs::write(
        proj.path().join("CLAUDE.md"),
        "- Always run unit tests before commit.\n",
    )
    .unwrap();

    let files = discover_context_files(proj.path(), false, None);
    assert_eq!(files.len(), 2);
    let report = analyze_context(&files, 400, 1500);
    let codes: Vec<&str> = report.findings.iter().map(|f| f.code.as_str()).collect();
    assert!(!codes.contains(&"CONFLICT_POLARITY"));
    assert!(codes.contains(&"DUP_RULE"));
}

#[test]
fn discovers_new_standard_agent_paths() {
    let proj = TempDir::new().unwrap();
    let home = TempDir::new().unwrap();

    fs::write(proj.path().join("AGENTS.override.md"), "- Always use uv.\n").unwrap();
    fs::create_dir_all(proj.path().join(".claude").join("rules")).unwrap();
    fs::write(
        proj.path().join(".claude").join("rules").join("rust.md"),
        "- Always run clippy.\n",
    )
    .unwrap();
    fs::create_dir_all(proj.path().join(".github").join("instructions")).unwrap();
    fs::write(
        proj.path()
            .join(".github")
            .join("instructions")
            .join("ci.instructions.md"),
        "- Always pin actions.\n",
    )
    .unwrap();

    let antigravity = home.path().join(".gemini").join("antigravity");
    fs::create_dir_all(&antigravity).unwrap();
    fs::write(
        antigravity.join("mcp_config.json"),
        r#"{"mcpServers":{"playwright":{"command":"npx"}}}"#,
    )
    .unwrap();

    let files = discover_context_files(proj.path(), true, Some(home.path()));
    let report = analyze_context(&files, 400, 1500);
    assert_eq!(report.summary.instruction_files, 3);
    assert_eq!(report.mcp_servers.len(), 1);
    assert_eq!(report.mcp_servers[0].server, "playwright");
}

#[test]
fn cli_nonexistent_path_returns_error_exit_code() {
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_context-lint"))
        .arg("/tmp/context-lint-definitely-does-not-exist-12345")
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("does not exist"));
}

#[cfg(unix)]
#[test]
fn circular_symlink_in_rules_dir_terminates_cleanly() {
    use std::os::unix::fs::symlink;

    let proj = TempDir::new().unwrap();
    let rules_dir = proj.path().join(".cursor").join("rules");
    fs::create_dir_all(&rules_dir).unwrap();
    fs::write(rules_dir.join("base.mdc"), "- Always run cargo test.\n").unwrap();
    symlink(&rules_dir, rules_dir.join("loop")).unwrap();

    let files = discover_context_files(proj.path(), false, None);
    assert_eq!(files.len(), 1);

    let report = analyze_context(&files, 400, 1500);
    assert_eq!(report.summary.instruction_files, 1);
}
