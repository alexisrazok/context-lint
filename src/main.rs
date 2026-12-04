mod analyzer;

use analyzer::{
    analyze_context_with_options, discover_context_files, fix_dual_root_instructions,
    load_project_config, validate_project_config, Agent, AnalyzeOptions, FixStatus, LintReport,
};
use clap::{Parser, ValueEnum};
use std::path::PathBuf;
use std::process::ExitCode;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum AgentFilter {
    All,
    Claude,
    Codex,
    Gemini,
    Cursor,
    Copilot,
    Antigravity,
}

impl AgentFilter {
    fn into_agent(self) -> Option<Agent> {
        match self {
            AgentFilter::All => None,
            AgentFilter::Claude => Some(Agent::Claude),
            AgentFilter::Codex => Some(Agent::Codex),
            AgentFilter::Gemini => Some(Agent::Gemini),
            AgentFilter::Cursor => Some(Agent::Cursor),
            AgentFilter::Copilot => Some(Agent::Copilot),
            AgentFilter::Antigravity => Some(Agent::Antigravity),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum OutputFormat {
    Text,
    Json,
    Sarif,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum FailOn {
    Error,
    Warning,
}

#[derive(Parser, Debug)]
#[command(
    name = "context-lint",
    version,
    about = "Audit AI agent context files, token budgets, MCP bloat, and conflicting rules."
)]
struct Cli {
    /// Project directory to audit
    #[arg(default_value = ".")]
    path: PathBuf,

    /// Ignore global (~/.claude, ~/.gemini, ~/.codex) configs
    #[arg(long)]
    no_global: bool,

    /// Filter analysis and budget to a specific agent
    #[arg(long, value_enum, default_value_t = AgentFilter::All)]
    agent: AgentFilter,

    /// Warning threshold for instruction files in estimated tokens (default: 400 or .contextlint.toml)
    #[arg(long)]
    max_tokens: Option<usize>,

    /// Error threshold for instruction files in estimated tokens (default: 1500 or .contextlint.toml)
    #[arg(long)]
    max_tokens_err: Option<usize>,

    /// Output format (text, json, sarif)
    #[arg(long, value_enum, default_value_t = OutputFormat::Text)]
    format: OutputFormat,

    /// Output JSON report (alias for --format json)
    #[arg(long)]
    json: bool,

    /// Exit with code 1 if findings at or above this severity exist
    #[arg(long, value_enum)]
    fail_on: Option<FailOn>,

    /// Exit with code 1 if any error-level findings exist (alias for --fail-on error)
    #[arg(long)]
    strict: bool,

    /// Automatically fix safe issues (e.g. symlink equivalent CLAUDE.md and AGENTS.md)
    #[arg(long)]
    fix: bool,

    /// Preview fixes without modifying files
    #[arg(long)]
    dry_run: bool,
}

fn print_report(report: &LintReport) {
    let s = &report.summary;
    println!("context-lint v{}", env!("CARGO_PKG_VERSION"));
    println!("{}", "=".repeat(60));
    println!(
        "Startup context estimate: ~{} tokens (instructions: {}, skills meta: {}, MCP schemas: {})",
        s.est_total_startup_tokens,
        s.est_instruction_tokens,
        s.est_skill_metadata_tokens,
        s.est_mcp_schema_tokens
    );

    if !report.per_agent.is_empty() {
        println!("\nPer-agent startup estimate:");
        for (agent, summary) in &report.per_agent {
            println!(
                "  {:12}: ~{:5} tok (instr: {}, skills: {}, mcp: {})",
                agent,
                summary.est_total_startup_tokens,
                summary.est_instruction_tokens,
                summary.est_skill_metadata_tokens,
                summary.est_mcp_schema_tokens
            );
        }
    }

    let instr: Vec<_> = report
        .files
        .iter()
        .filter(|f| f.kind == "instructions")
        .collect();
    if !instr.is_empty() {
        println!("\nInstruction files:");
        for f in instr {
            println!(
                "  [{:7}] {:5} tok | {:4} lines | {}",
                f.scope, f.est_tokens, f.lines, f.path
            );
        }
    }

    if !report.mcp_servers.is_empty() {
        println!("\nMCP servers ({}):", report.mcp_servers.len());
        for m in &report.mcp_servers {
            println!(
                "  [{:7}] ~{:4} tok | {} ({})",
                m.scope, m.est_tokens, m.server, m.file
            );
        }
    }

    println!("\nFindings ({}):", report.findings.len());
    if report.findings.is_empty() {
        println!("  No issues found.");
        return;
    }
    for fd in &report.findings {
        println!(
            "  [{:7}] {}: {}",
            fd.severity.to_uppercase(),
            fd.code,
            fd.message
        );
        for r in &fd.files {
            println!("            -> {}", r);
        }
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    if !cli.path.exists() {
        eprintln!("Error: path '{}' does not exist.", cli.path.display());
        return ExitCode::from(1);
    }
    if !cli.path.is_dir() {
        eprintln!("Error: path '{}' is not a directory.", cli.path.display());
        return ExitCode::from(1);
    }
    let root = std::fs::canonicalize(&cli.path).unwrap_or(cli.path);
    let config = load_project_config(&root);

    let mut files = discover_context_files(&root, !cli.no_global, None);
    let format = if cli.json {
        OutputFormat::Json
    } else {
        cli.format
    };

    if cli.fix || cli.dry_run {
        if cli.agent != AgentFilter::All {
            let agent_name = cli
                .agent
                .into_agent()
                .map(|a| a.as_str())
                .unwrap_or("all");
            eprintln!(
                "Skipping --fix: DUAL_ROOT_INSTRUCTIONS requires --agent all (got --agent {}).",
                agent_name
            );
        } else {
            match fix_dual_root_instructions(&files, cli.dry_run) {
                Ok(FixStatus::Fixed {
                    claude_path,
                    agents_path,
                }) => {
                    if format == OutputFormat::Text {
                        println!(
                            "Fixed DUAL_ROOT_INSTRUCTIONS: replaced {} with symlink -> {}",
                            claude_path.display(),
                            agents_path
                                .file_name()
                                .and_then(|s| s.to_str())
                                .unwrap_or("AGENTS.md")
                        );
                    }
                    files = discover_context_files(&root, !cli.no_global, None);
                }
                Ok(FixStatus::DryRun {
                    claude_path,
                    agents_path,
                }) => {
                    if format == OutputFormat::Text {
                        println!(
                            "[dry-run] Would replace {} with symlink -> {}",
                            claude_path.display(),
                            agents_path
                                .file_name()
                                .and_then(|s| s.to_str())
                                .unwrap_or("AGENTS.md")
                        );
                    }
                }
                Ok(FixStatus::ContentDiffers {
                    claude_path,
                    agents_path,
                }) => {
                    if format == OutputFormat::Text {
                        eprintln!(
                            "Cannot auto-fix DUAL_ROOT_INSTRUCTIONS: {} and {} have different content. Run `dotagents unify` to merge them.",
                            claude_path.display(),
                            agents_path.display()
                        );
                    }
                }
                Ok(FixStatus::NoDualRoot) => {}
                Err(err) => {
                    eprintln!("Error applying fix: {}", err);
                    return ExitCode::from(1);
                }
            }
        }
    }

    let opts = AnalyzeOptions {
        max_tokens_warn: cli.max_tokens.or(config.warn_tokens).unwrap_or(400),
        max_tokens_err: cli.max_tokens_err.or(config.err_tokens).unwrap_or(1500),
        agent: cli.agent.into_agent(),
        ignore_rules: config.ignore_rules,
    };
    let mut report = analyze_context_with_options(&files, &opts);
    if files.is_empty() {
        if let Some(cfg_finding) = validate_project_config(&root) {
            report.findings.push(cfg_finding);
        }
    }

    match format {
        OutputFormat::Json => {
            println!(
                "{}",
                serde_json::to_string_pretty(&report).unwrap_or_else(|_| "{}".into())
            );
        }
        OutputFormat::Sarif => {
            println!(
                "{}",
                serde_json::to_string_pretty(&report.to_sarif()).unwrap_or_else(|_| "{}".into())
            );
        }
        OutputFormat::Text => {
            print_report(&report);
        }
    }

    let fail_on = cli
        .fail_on
        .or(if cli.strict { Some(FailOn::Error) } else { None });
    let should_fail = match fail_on {
        Some(FailOn::Error) => report.findings.iter().any(|f| f.severity == "error"),
        Some(FailOn::Warning) => report
            .findings
            .iter()
            .any(|f| f.severity == "error" || f.severity == "warning"),
        None => false,
    };

    if should_fail {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    }
}
