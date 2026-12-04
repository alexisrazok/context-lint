#[path = "../src/analyzer.rs"]
mod analyzer;

use analyzer::{
    analyze_context, analyze_context_with_options, discover_context_files, estimate_tokens,
    fix_dual_root_instructions, load_project_config, Agent, AnalyzeOptions, FixStatus,
};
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
    symlink(
        proj.path().join("missing.md"),
        proj.path().join("AGENTS.md"),
    )
    .unwrap();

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
    fs::write(
        proj.path().join(".cursor").join("mcp.json"),
        "{ invalid json",
    )
    .unwrap();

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
    let names: Vec<&str> = report
        .mcp_servers
        .iter()
        .map(|m| m.server.as_str())
        .collect();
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

#[test]
fn per_agent_budget_and_agent_filter_claude() {
    let proj = TempDir::new().unwrap();
    let home = TempDir::new().unwrap();

    fs::write(proj.path().join("CLAUDE.md"), "- Always use pnpm.\n").unwrap();
    fs::write(proj.path().join("AGENTS.md"), "- Always use npm.\n").unwrap();
    fs::write(
        proj.path().join(".mcp.json"),
        r#"{"mcpServers":{"linear":{"command":"npx"}}}"#,
    )
    .unwrap();

    let gemini_cfg = home.path().join(".gemini").join("config");
    fs::create_dir_all(&gemini_cfg).unwrap();
    fs::write(
        gemini_cfg.join("mcp_config.json"),
        r#"{"mcpServers":{"github":{"command":"npx"}}}"#,
    )
    .unwrap();

    let files = discover_context_files(proj.path(), true, Some(home.path()));
    let full = analyze_context(&files, 400, 1500);
    assert!(full.per_agent.contains_key("claude"));
    assert!(full.per_agent.contains_key("gemini"));
    assert!(full.per_agent.contains_key("codex"));
    assert_eq!(full.per_agent["claude"].mcp_servers, 1);
    assert_eq!(full.per_agent["claude"].est_mcp_schema_tokens, 2400);
    assert_eq!(full.per_agent["gemini"].mcp_servers, 1);
    assert_eq!(full.per_agent["gemini"].est_mcp_schema_tokens, 4500);

    let claude_only = analyze_context_with_options(
        &files,
        &AnalyzeOptions {
            max_tokens_warn: 400,
            max_tokens_err: 1500,
            agent: Some(Agent::Claude),
            ignore_rules: Vec::new(),
        },
    );
    let codes: Vec<&str> = claude_only
        .findings
        .iter()
        .map(|f| f.code.as_str())
        .collect();
    assert!(!codes.contains(&"DUAL_ROOT_INSTRUCTIONS"));
    assert!(!codes.contains(&"CONFLICT_PACKAGE_MANAGER"));
    assert!(!codes.contains(&"HEAVY_GLOBAL_MCP"));
    assert_eq!(claude_only.summary.instruction_files, 1);
    assert_eq!(claude_only.summary.mcp_servers, 1);

    let cli_out = std::process::Command::new(env!("CARGO_BIN_EXE_context-lint"))
        .arg(proj.path())
        .args(["--no-global", "--agent", "claude", "--json"])
        .output()
        .unwrap();
    assert!(cli_out.status.success());
    let json: serde_json::Value = serde_json::from_slice(&cli_out.stdout).unwrap();
    assert_eq!(json["summary"]["instruction_files"], 1);
    assert!(json["per_agent"]["claude"].is_object());
    assert!(json["per_agent"]["codex"].is_null());
}

#[test]
fn skill_frontmatter_real_tokens_and_dup_skill() {
    let proj = TempDir::new().unwrap();

    let s1 = proj.path().join(".agents").join("skills").join("alpha");
    let s2 = proj.path().join(".claude").join("skills").join("alpha");
    let s3 = proj.path().join(".claude").join("skills").join("broken");
    fs::create_dir_all(&s1).unwrap();
    fs::create_dir_all(&s2).unwrap();
    fs::create_dir_all(&s3).unwrap();

    let desc = "A detailed skill description that explains how to audit and refactor Rust workspaces safely.";
    fs::write(
        s1.join("SKILL.md"),
        format!("---\nname: alpha\ndescription: {}\n---\n\n# Body\n", desc),
    )
    .unwrap();
    fs::write(
        s2.join("SKILL.md"),
        "---\nname: alpha\ndescription: Duplicate alpha skill.\n---\n",
    )
    .unwrap();
    fs::write(s3.join("SKILL.md"), "# No frontmatter at all\n").unwrap();

    let files = discover_context_files(proj.path(), false, None);
    let report = analyze_context(&files, 400, 1500);
    let codes: Vec<&str> = report.findings.iter().map(|f| f.code.as_str()).collect();

    assert!(codes.contains(&"DUP_SKILL"));
    assert!(codes.contains(&"SKILL_FRONTMATTER"));
    let expected_s1 = estimate_tokens(&format!("alpha: {}", desc));
    let expected_s2 = estimate_tokens("alpha: Duplicate alpha skill.");
    assert_eq!(
        report.summary.est_skill_metadata_tokens,
        expected_s1 + expected_s2 + 80
    );
}

#[cfg(unix)]
#[test]
fn skill_symlink_does_not_trigger_dup_skill() {
    use std::os::unix::fs::symlink;

    let proj = TempDir::new().unwrap();
    let s1 = proj.path().join(".agents").join("skills").join("shared");
    let s2 = proj.path().join(".claude").join("skills").join("shared");
    fs::create_dir_all(&s1).unwrap();
    fs::create_dir_all(&s2).unwrap();
    fs::write(
        s1.join("SKILL.md"),
        "---\nname: shared\ndescription: Shared skill.\n---\n",
    )
    .unwrap();
    symlink(s1.join("SKILL.md"), s2.join("SKILL.md")).unwrap();

    let files = discover_context_files(proj.path(), false, None);
    let report = analyze_context(&files, 400, 1500);
    let codes: Vec<&str> = report.findings.iter().map(|f| f.code.as_str()).collect();
    assert!(!codes.contains(&"DUP_SKILL"));
}

#[test]
fn exposed_secret_detects_literals_and_ignores_vault_and_env_refs() {
    let proj = TempDir::new().unwrap();
    fs::write(
        proj.path().join("CLAUDE.md"),
        "Use OPENAI_API_KEY=${sk-placeholder-value} or secret://sk-ant-api03-1234567890abcdef.\n",
    )
    .unwrap();
    fs::write(
        proj.path().join(".mcp.json"),
        r#"{"mcpServers":{"gh":{"command":"npx","env":{"GITHUB_TOKEN":"ghp_1234567890abcdef1234","SAFE":"${GITHUB_TOKEN}","VAULT":"secret://github/token"}}}}"#,
    )
    .unwrap();

    let files = discover_context_files(proj.path(), false, None);
    let report = analyze_context(&files, 400, 1500);
    let secret_findings: Vec<_> = report
        .findings
        .iter()
        .filter(|f| f.code == "EXPOSED_SECRET")
        .collect();
    assert_eq!(secret_findings.len(), 1);
    assert_eq!(secret_findings[0].severity, "error");
    assert!(secret_findings[0].message.contains("agent-vault"));
}

#[test]
fn near_dup_rule_detects_paraphrased_directives() {
    let proj = TempDir::new().unwrap();
    fs::write(
        proj.path().join("CLAUDE.md"),
        "- Always run integration tests before pushing commits.\n",
    )
    .unwrap();
    fs::write(
        proj.path().join("GEMINI.md"),
        "- Must run integration tests before pushing any commits.\n",
    )
    .unwrap();

    let files = discover_context_files(proj.path(), false, None);
    let report = analyze_context(&files, 400, 1500);
    let codes: Vec<&str> = report.findings.iter().map(|f| f.code.as_str()).collect();
    assert!(codes.contains(&"NEAR_DUP_RULE"));
    assert!(!codes.contains(&"DUP_RULE"));
}

#[test]
fn project_config_and_inline_disable_suppress_findings() {
    let proj = TempDir::new().unwrap();
    fs::write(
        proj.path().join(".contextlint.toml"),
        "warn_tokens = 10\nerr_tokens = 500\nignore_rules = [\"DUAL_ROOT_INSTRUCTIONS\"]\n",
    )
    .unwrap();
    fs::write(
        proj.path().join("CLAUDE.md"),
        "<!-- context-lint-disable BLOAT_WARN -->\n- Always write clean, well-tested, maintainable Rust code for every module in this repository.\n",
    )
    .unwrap();
    fs::write(proj.path().join("AGENTS.md"), "- Always write tests.\n").unwrap();

    let cfg = load_project_config(proj.path());
    assert_eq!(cfg.warn_tokens, Some(10));
    let files = discover_context_files(proj.path(), false, None);
    let report = analyze_context_with_options(
        &files,
        &AnalyzeOptions {
            max_tokens_warn: cfg.warn_tokens.unwrap(),
            max_tokens_err: cfg.err_tokens.unwrap(),
            agent: None,
            ignore_rules: cfg.ignore_rules,
        },
    );
    let codes: Vec<&str> = report.findings.iter().map(|f| f.code.as_str()).collect();
    assert!(!codes.contains(&"DUAL_ROOT_INSTRUCTIONS"));
    assert!(!codes.contains(&"BLOAT_WARN"));
}

#[test]
fn sarif_output_is_valid_and_fail_on_warning_exits_nonzero() {
    let proj = TempDir::new().unwrap();
    fs::write(proj.path().join("CLAUDE.md"), "- Always use pnpm.\n").unwrap();
    fs::write(proj.path().join("AGENTS.md"), "- Always use pnpm.\n").unwrap();

    let files = discover_context_files(proj.path(), false, None);
    let report = analyze_context(&files, 400, 1500);
    let sarif_val = report.to_sarif();
    assert_eq!(sarif_val["version"], "2.1.0");

    let out = std::process::Command::new(env!("CARGO_BIN_EXE_context-lint"))
        .arg(proj.path())
        .args(["--no-global", "--format", "sarif", "--fail-on", "warning"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let parsed: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(parsed["version"], "2.1.0");
    let results = parsed["runs"][0]["results"].as_array().unwrap();
    assert!(results
        .iter()
        .any(|r| r["ruleId"] == "DUAL_ROOT_INSTRUCTIONS"));
}

#[cfg(unix)]
#[test]
fn fix_dual_root_instructions_symlinks_equivalent_and_warns_when_different() {
    let proj_eq = TempDir::new().unwrap();
    fs::write(proj_eq.path().join("CLAUDE.md"), "- Always use uv.\n").unwrap();
    fs::write(proj_eq.path().join("AGENTS.md"), "- Always use uv.\n").unwrap();

    let files_eq = discover_context_files(proj_eq.path(), false, None);
    let dry = fix_dual_root_instructions(&files_eq, true).unwrap();
    assert!(matches!(dry, FixStatus::DryRun { .. }));
    assert!(!fs::symlink_metadata(proj_eq.path().join("CLAUDE.md"))
        .unwrap()
        .file_type()
        .is_symlink());

    let out = std::process::Command::new(env!("CARGO_BIN_EXE_context-lint"))
        .arg(proj_eq.path())
        .args(["--no-global", "--fix"])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(fs::symlink_metadata(proj_eq.path().join("CLAUDE.md"))
        .unwrap()
        .file_type()
        .is_symlink());

    let proj_diff = TempDir::new().unwrap();
    fs::write(proj_diff.path().join("CLAUDE.md"), "- Always use uv.\n").unwrap();
    fs::write(proj_diff.path().join("AGENTS.md"), "- Always use poetry.\n").unwrap();
    let files_diff = discover_context_files(proj_diff.path(), false, None);
    let diff_res = fix_dual_root_instructions(&files_diff, false).unwrap();
    assert!(matches!(diff_res, FixStatus::ContentDiffers { .. }));

    let out_diff = std::process::Command::new(env!("CARGO_BIN_EXE_context-lint"))
        .arg(proj_diff.path())
        .args(["--no-global", "--fix"])
        .output()
        .unwrap();
    assert!(out_diff.status.success());
    let stderr = String::from_utf8_lossy(&out_diff.stderr);
    assert!(stderr.contains("dotagents unify"));
}

#[test]
fn unicode_whitespace_before_secret_does_not_panic() {
    let proj = TempDir::new().unwrap();
    fs::write(
        proj.path().join("CLAUDE.md"),
        "API_KEY\u{00A0}sk-ant-1234567890abcdef\nVAULT\u{2003}secret://sk-ant-1234567890abcdef\n",
    )
    .unwrap();

    let files = discover_context_files(proj.path(), false, None);
    let report = analyze_context(&files, 400, 1500);
    let secret_findings: Vec<_> = report
        .findings
        .iter()
        .filter(|f| f.code == "EXPOSED_SECRET")
        .collect();
    assert_eq!(secret_findings.len(), 1);
}

#[test]
fn unclosed_env_placeholder_before_real_secret_is_detected() {
    let proj = TempDir::new().unwrap();
    fs::write(
        proj.path().join("CLAUDE.md"),
        "TOKEN=${UNCLOSED sk-ant-1234567890abcdef\nOTHER=${UNCLOSED sk-ant-abcdef1234567890 ${VALID}\n",
    )
    .unwrap();

    let files = discover_context_files(proj.path(), false, None);
    let report = analyze_context(&files, 400, 1500);
    let secret_findings: Vec<_> = report
        .findings
        .iter()
        .filter(|f| f.code == "EXPOSED_SECRET")
        .collect();
    assert_eq!(secret_findings.len(), 2);
}

#[cfg(unix)]
#[test]
fn claude_subdir_and_agents_md_not_broken_by_fix() {
    let proj = TempDir::new().unwrap();
    let claude_dir = proj.path().join(".claude");
    fs::create_dir_all(&claude_dir).unwrap();
    fs::write(claude_dir.join("CLAUDE.md"), "- Always use uv.\n").unwrap();
    fs::write(proj.path().join("AGENTS.md"), "- Always use uv.\n").unwrap();

    let files = discover_context_files(proj.path(), false, None);
    let report = analyze_context(&files, 400, 1500);
    assert!(!report
        .findings
        .iter()
        .any(|f| f.code == "DUAL_ROOT_INSTRUCTIONS"));

    let status = fix_dual_root_instructions(&files, false).unwrap();
    assert_eq!(status, FixStatus::NoDualRoot);
    assert!(!fs::symlink_metadata(claude_dir.join("CLAUDE.md"))
        .unwrap()
        .file_type()
        .is_symlink());
}

#[test]
fn disabled_mcpjson_servers_does_not_affect_cursor_mcp() {
    let proj = TempDir::new().unwrap();
    let home = TempDir::new().unwrap();

    fs::write(
        proj.path().join(".mcp.json"),
        r#"{"mcpServers":{"shared-srv":{"command":"node"}}}"#,
    )
    .unwrap();
    let cursor_dir = proj.path().join(".cursor");
    fs::create_dir_all(&cursor_dir).unwrap();
    fs::write(
        cursor_dir.join("mcp.json"),
        r#"{"mcpServers":{"shared-srv":{"command":"node"}}}"#,
    )
    .unwrap();

    let proj_key = proj.path().to_string_lossy().into_owned();
    let claude_json = format!(
        r#"{{"projects":{{"{}":{{"disabledMcpjsonServers":["shared-srv"]}}}}}}"#,
        proj_key.replace('\\', "\\\\")
    );
    fs::write(home.path().join(".claude.json"), claude_json).unwrap();

    let files = discover_context_files(proj.path(), true, Some(home.path()));
    let report = analyze_context(&files, 400, 1500);
    assert_eq!(report.mcp_servers.len(), 1);
    assert!(
        report.mcp_servers[0].file.ends_with(".cursor/mcp.json")
            || report.mcp_servers[0].file.ends_with(".cursor\\mcp.json")
    );
}

#[test]
fn invalid_contextlint_toml_emits_warning() {
    let proj = TempDir::new().unwrap();
    fs::write(
        proj.path().join(".contextlint.toml"),
        "warn_tokens = [invalid\n",
    )
    .unwrap();
    fs::write(proj.path().join("CLAUDE.md"), "- Always use cargo test.\n").unwrap();

    let files = discover_context_files(proj.path(), false, None);
    let report = analyze_context(&files, 400, 1500);
    let cfg_findings: Vec<_> = report
        .findings
        .iter()
        .filter(|f| f.code == "INVALID_CONFIG")
        .collect();
    assert_eq!(cfg_findings.len(), 1);
    assert_eq!(cfg_findings[0].severity, "warning");
}

#[test]
fn inline_disable_inside_code_block_is_ignored_and_sarif_uses_relative_uris() {
    let proj = TempDir::new().unwrap();
    fs::write(
        proj.path().join("CLAUDE.md"),
        "```html\n<!-- context-lint-disable DUAL_ROOT_INSTRUCTIONS -->\n```\n- Always use pnpm.\n",
    )
    .unwrap();
    fs::write(proj.path().join("AGENTS.md"), "- Always use pnpm.\n").unwrap();

    let files = discover_context_files(proj.path(), false, None);
    let report = analyze_context(&files, 400, 1500);
    assert!(report
        .findings
        .iter()
        .any(|f| f.code == "DUAL_ROOT_INSTRUCTIONS"));

    let sarif = report.to_sarif();
    let results = sarif["runs"][0]["results"].as_array().unwrap();
    let dual = results
        .iter()
        .find(|r| r["ruleId"] == "DUAL_ROOT_INSTRUCTIONS")
        .unwrap();
    let uri = dual["locations"][0]["physicalLocation"]["artifactLocation"]["uri"]
        .as_str()
        .unwrap();
    assert_eq!(uri, "CLAUDE.md");
}

#[test]
fn fix_dual_root_dry_run_and_content_differs_cross_platform() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();

    fs::write(root.join("CLAUDE.md"), "# Rules\nUse pnpm.\r\n").unwrap();
    fs::write(root.join("AGENTS.md"), "# Rules\nUse pnpm.\n").unwrap();

    let files = discover_context_files(root, false, None);
    let status = fix_dual_root_instructions(&files, true).unwrap();
    assert!(matches!(status, FixStatus::DryRun { .. }));

    fs::write(root.join("AGENTS.md"), "# Rules\nUse npm.\n").unwrap();
    let files_diff = discover_context_files(root, false, None);
    let diff_status = fix_dual_root_instructions(&files_diff, false).unwrap();
    assert!(matches!(diff_status, FixStatus::ContentDiffers { .. }));
}

#[test]
fn exposed_secret_detected_in_skill_md() {
    let proj = TempDir::new().unwrap();
    let skill_dir = proj.path().join(".claude").join("skills").join("deploy");
    fs::create_dir_all(&skill_dir).unwrap();
    let fake_token = ["sk-ant-", "api03-abcdefghij123456"].concat();
    fs::write(
        skill_dir.join("SKILL.md"),
        format!(
            "---\nname: deploy\ndescription: Deploy helper\n---\nUse token {} in CI.\n",
            fake_token
        ),
    )
    .unwrap();

    let files = discover_context_files(proj.path(), false, None);
    let report = analyze_context(&files, 400, 1500);
    assert!(
        report.findings.iter().any(|f| f.code == "EXPOSED_SECRET"),
        "expected EXPOSED_SECRET in SKILL.md, got: {:?}",
        report.findings
    );
}

#[test]
fn dup_rule_redacts_exposed_secret_in_snippet() {
    let proj = TempDir::new().unwrap();
    let fake_token = ["sk-ant-", "api03-abcdefghij123456"].concat();
    let rule = format!("- Never commit {} to the repository.", fake_token);
    fs::write(proj.path().join("CLAUDE.md"), format!("{}\n", rule)).unwrap();
    fs::write(proj.path().join("AGENTS.md"), format!("{}\n", rule)).unwrap();

    let files = discover_context_files(proj.path(), false, None);
    let report = analyze_context(&files, 400, 1500);
    let dup = report
        .findings
        .iter()
        .find(|f| f.code == "DUP_RULE")
        .expect("expected DUP_RULE finding");
    assert!(dup.message.contains("[REDACTED]"));
    assert!(!dup.message.contains(&fake_token));
}

#[cfg(unix)]
#[test]
fn broken_symlink_skill_is_visible_with_agent_claude() {
    let proj = TempDir::new().unwrap();
    let skill_dir = proj.path().join(".claude").join("skills").join("demo");
    fs::create_dir_all(&skill_dir).unwrap();
    std::os::unix::fs::symlink(
        proj.path().join("nonexistent-target.md"),
        skill_dir.join("SKILL.md"),
    )
    .unwrap();

    let files = discover_context_files(proj.path(), false, None);
    let report = analyze_context_with_options(
        &files,
        &AnalyzeOptions {
            max_tokens_warn: 400,
            max_tokens_err: 1500,
            agent: Some(Agent::Claude),
            ignore_rules: Vec::new(),
        },
    );
    assert!(
        report.findings.iter().any(|f| f.code == "BROKEN_SYMLINK"),
        "expected BROKEN_SYMLINK for .claude/skills/demo/SKILL.md with --agent claude"
    );
}

#[test]
fn must_not_directive_conflicts_with_always_directive() {
    let proj = TempDir::new().unwrap();
    fs::write(
        proj.path().join("CLAUDE.md"),
        "- Must not commit secrets to git history.\n",
    )
    .unwrap();
    fs::write(
        proj.path().join("AGENTS.md"),
        "- Always commit secrets to git history.\n",
    )
    .unwrap();

    let files = discover_context_files(proj.path(), false, None);
    let report = analyze_context(&files, 400, 1500);
    assert!(
        report
            .findings
            .iter()
            .any(|f| f.code == "CONFLICT_POLARITY"),
        "expected CONFLICT_POLARITY between 'Must not' and 'Always', got: {:?}",
        report.findings
    );
}

#[test]
fn unknown_field_in_contextlint_toml_emits_invalid_config() {
    let proj = TempDir::new().unwrap();
    fs::write(
        proj.path().join(".contextlint.toml"),
        "warn_tokens = 400\nunknown_option = true\n",
    )
    .unwrap();
    fs::write(proj.path().join("CLAUDE.md"), "- Always run tests.\n").unwrap();

    let files = discover_context_files(proj.path(), false, None);
    let (_cfg, cfg_finding) = analyzer::load_project_config_checked(proj.path());
    assert!(cfg_finding.is_some());
    let report = analyzer::analyze_context_with_config_finding(
        &files,
        &AnalyzeOptions {
            max_tokens_warn: 400,
            max_tokens_err: 1500,
            ignore_rules: Vec::new(),
            agent: None,
        },
        cfg_finding,
    );
    assert!(
        report.findings.iter().any(|f| f.code == "INVALID_CONFIG"),
        "expected INVALID_CONFIG for unknown field, got: {:?}",
        report.findings
    );
}

#[cfg(unix)]
#[test]
fn broken_symlink_contextlint_toml_emits_invalid_config_and_clean_sarif() {
    let proj = TempDir::new().unwrap();
    std::os::unix::fs::symlink(
        proj.path().join("missing-config.toml"),
        proj.path().join(".contextlint.toml"),
    )
    .unwrap();

    let (_cfg, cfg_finding) = analyzer::load_project_config_checked(proj.path());
    let finding = cfg_finding.expect("expected INVALID_CONFIG for broken symlink");
    assert_eq!(finding.code, "INVALID_CONFIG");

    let report = analyzer::analyze_context_with_config_finding(
        &[],
        &AnalyzeOptions {
            max_tokens_warn: 400,
            max_tokens_err: 1500,
            agent: None,
            ignore_rules: Vec::new(),
        },
        Some(finding),
    );
    let sarif = report.to_sarif();
    let uri = sarif["runs"][0]["results"][0]["locations"][0]["physicalLocation"]
        ["artifactLocation"]["uri"]
        .as_str()
        .unwrap();
    assert_eq!(uri, ".contextlint.toml");
}

#[test]
fn invalid_codex_toml_redacts_secrets_in_invalid_mcp_config() {
    let proj = TempDir::new().unwrap();
    let home = TempDir::new().unwrap();
    let codex_dir = home.path().join(".codex");
    fs::create_dir_all(&codex_dir).unwrap();
    fs::write(
        codex_dir.join("config.toml"),
        "[mcp_servers.demo]\napi_key = sk-1234567890abcdef\n",
    )
    .unwrap();

    let files = discover_context_files(proj.path(), true, Some(home.path()));
    let report = analyze_context(&files, 400, 1500);
    let finding = report
        .findings
        .iter()
        .find(|f| f.code == "INVALID_MCP_CONFIG")
        .expect("expected INVALID_MCP_CONFIG for malformed .codex/config.toml");
    assert!(
        finding.message.contains("[REDACTED]"),
        "expected redacted secret in message, got: {}",
        finding.message
    );
    assert!(
        !finding.message.contains("sk-1234567890abcdef"),
        "secret leaked in INVALID_MCP_CONFIG message: {}",
        finding.message
    );
}
