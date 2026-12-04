use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

const MAX_FILE_BYTES: u64 = 10 * 1024 * 1024; // 10 MiB safety cap
const DEFAULT_MCP_OVERHEAD: usize = 1200;

const INSTRUCTION_PATTERNS: &[&str] = &[
    "CLAUDE.md",
    "CLAUDE.local.md",
    "AGENTS.md",
    "AGENTS.override.md",
    "GEMINI.md",
    ".cursorrules",
    ".github/copilot-instructions.md",
    ".claude/CLAUDE.md",
];

const MCP_PROJECT_FILES: &[&str] = &[".mcp.json", ".vscode/mcp.json", ".cursor/mcp.json"];

#[derive(Debug, Clone, Serialize)]
pub struct ContextFile {
    pub path: String,
    pub scope: String,
    pub kind: String,
    pub lines: usize,
    pub est_tokens: usize,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<String>,
    #[serde(skip)]
    pub content: String,
    #[serde(skip)]
    pub is_symlink: bool,
    #[serde(skip)]
    pub file_name: String,
    #[serde(skip)]
    pub project_root: Option<PathBuf>,
}

#[derive(Debug, Clone, Serialize)]
pub struct McpServerInfo {
    pub server: String,
    pub scope: String,
    pub est_tokens: usize,
    pub file: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct Finding {
    pub severity: String,
    pub code: String,
    pub message: String,
    pub files: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Summary {
    pub instruction_files: usize,
    pub skill_files: usize,
    pub mcp_servers: usize,
    pub est_instruction_tokens: usize,
    pub est_skill_metadata_tokens: usize,
    pub est_mcp_schema_tokens: usize,
    pub est_total_startup_tokens: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Agent {
    Claude,
    Codex,
    Gemini,
    Cursor,
    Copilot,
    Antigravity,
}

impl Agent {
    pub const ALL: [Agent; 6] = [
        Agent::Claude,
        Agent::Codex,
        Agent::Gemini,
        Agent::Cursor,
        Agent::Copilot,
        Agent::Antigravity,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Agent::Claude => "claude",
            Agent::Codex => "codex",
            Agent::Gemini => "gemini",
            Agent::Cursor => "cursor",
            Agent::Copilot => "copilot",
            Agent::Antigravity => "antigravity",
        }
    }

    fn bit(self) -> u8 {
        1u8 << (self as u8)
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectConfig {
    pub warn_tokens: Option<usize>,
    pub err_tokens: Option<usize>,
    #[serde(default)]
    pub ignore_rules: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct AnalyzeOptions {
    pub max_tokens_warn: usize,
    pub max_tokens_err: usize,
    pub agent: Option<Agent>,
    pub ignore_rules: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct LintReport {
    pub files: Vec<ContextFile>,
    pub mcp_servers: Vec<McpServerInfo>,
    pub summary: Summary,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub per_agent: BTreeMap<String, Summary>,
    pub findings: Vec<Finding>,
    #[serde(skip)]
    pub project_root: Option<PathBuf>,
}

#[derive(Debug, Clone)]
struct Directive {
    source: String,
    line_no: usize,
    raw: String,
    polarity: char,
    normalized: String,
}

pub fn estimate_tokens(text: &str) -> usize {
    if text.is_empty() {
        return 0;
    }
    let char_est = text.chars().count() as f64 / 4.0;
    let word_est = text.split_whitespace().count() as f64 * 1.25;
    ((char_est + word_est) / 2.0).floor().max(1.0) as usize
}

fn read_text_capped(path: &Path) -> Option<String> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_FILE_BYTES {
        return None;
    }
    let bytes = fs::read(path).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

fn is_file_or_symlink(path: &Path) -> bool {
    path.is_file()
        || fs::symlink_metadata(path)
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false)
}

fn track_file(
    out: &mut Vec<ContextFile>,
    seen: &mut HashMap<PathBuf, usize>,
    path: PathBuf,
    scope: &str,
    kind: &str,
    project_root: &Path,
) {
    let is_symlink = fs::symlink_metadata(&path)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false);

    if is_symlink && fs::metadata(&path).is_err() {
        if !seen.contains_key(&path) {
            let idx = out.len();
            seen.insert(path.clone(), idx);
            let file_name = path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or_default()
                .to_string();
            out.push(ContextFile {
                path: path.to_string_lossy().into_owned(),
                scope: scope.to_string(),
                kind: "broken_symlink".to_string(),
                lines: 0,
                est_tokens: 0,
                aliases: Vec::new(),
                content: String::new(),
                is_symlink: true,
                file_name,
                project_root: Some(project_root.to_path_buf()),
            });
        }
        return;
    }

    let canonical = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
    if let Some(&idx) = seen.get(&canonical) {
        let alias = path.to_string_lossy().into_owned();
        if out[idx].path != alias && !out[idx].aliases.contains(&alias) {
            out[idx].aliases.push(alias);
        }
        return;
    }

    if let Some(content) = read_text_capped(&path) {
        let idx = out.len();
        seen.insert(canonical, idx);
        let lines = content.lines().count();
        let est_tokens = estimate_tokens(&content);
        let file_name = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or_default()
            .to_string();
        out.push(ContextFile {
            path: path.to_string_lossy().into_owned(),
            scope: scope.to_string(),
            kind: kind.to_string(),
            lines,
            est_tokens,
            aliases: Vec::new(),
            content,
            is_symlink,
            file_name,
            project_root: Some(project_root.to_path_buf()),
        });
    }
}

fn scan_skills_dir(
    out: &mut Vec<ContextFile>,
    seen: &mut HashMap<PathBuf, usize>,
    dir: &Path,
    scope: &str,
    project_root: &Path,
) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries
        .filter_map(|e| e.ok())
        .map(|e| e.path().join("SKILL.md"))
        .filter(|p| is_file_or_symlink(p))
        .collect();
    paths.sort();
    for skill_md in paths {
        track_file(out, seen, skill_md, scope, "skill", project_root);
    }
}

fn collect_files_recursive(
    dir: &Path,
    suffixes: &[&str],
    acc: &mut Vec<PathBuf>,
    visited: &mut HashSet<PathBuf>,
) {
    let canonical = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    if !visited.insert(canonical) {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut subdirs = Vec::new();
    for entry in entries.filter_map(|e| e.ok()) {
        let p = entry.path();
        if p.is_dir() {
            subdirs.push(p);
        } else if is_file_or_symlink(&p) {
            let name_lower = p
                .file_name()
                .and_then(|s| s.to_str())
                .map(|s| s.to_lowercase())
                .unwrap_or_default();
            if suffixes.iter().any(|suf| name_lower.ends_with(suf)) {
                acc.push(p);
            }
        }
    }
    subdirs.sort();
    for sd in subdirs {
        collect_files_recursive(&sd, suffixes, acc, visited);
    }
}

fn scan_rules_dir(
    out: &mut Vec<ContextFile>,
    seen: &mut HashMap<PathBuf, usize>,
    dir: &Path,
    scope: &str,
    suffixes: &[&str],
    project_root: &Path,
) {
    let mut rule_paths = Vec::new();
    let mut visited = HashSet::new();
    collect_files_recursive(dir, suffixes, &mut rule_paths, &mut visited);
    rule_paths.sort();
    for rp in rule_paths {
        track_file(out, seen, rp, scope, "instructions", project_root);
    }
}

pub fn discover_context_files(
    project_root: &Path,
    include_global: bool,
    home_override: Option<&Path>,
) -> Vec<ContextFile> {
    let mut files = Vec::new();
    let mut seen = HashMap::new();

    for rel in INSTRUCTION_PATTERNS {
        let mut p = project_root.to_path_buf();
        for seg in rel.split('/') {
            p.push(seg);
        }
        track_file(
            &mut files,
            &mut seen,
            p,
            "project",
            "instructions",
            project_root,
        );
    }

    scan_rules_dir(
        &mut files,
        &mut seen,
        &project_root.join(".cursor").join("rules"),
        "project",
        &[".mdc", ".md"],
        project_root,
    );
    scan_rules_dir(
        &mut files,
        &mut seen,
        &project_root.join(".claude").join("rules"),
        "project",
        &[".md"],
        project_root,
    );
    scan_rules_dir(
        &mut files,
        &mut seen,
        &project_root.join(".github").join("instructions"),
        "project",
        &[".instructions.md"],
        project_root,
    );

    scan_skills_dir(
        &mut files,
        &mut seen,
        &project_root.join(".agents").join("skills"),
        "project",
        project_root,
    );
    scan_skills_dir(
        &mut files,
        &mut seen,
        &project_root.join(".claude").join("skills"),
        "project",
        project_root,
    );

    for rel in MCP_PROJECT_FILES {
        let mut p = project_root.to_path_buf();
        for seg in rel.split('/') {
            p.push(seg);
        }
        track_file(&mut files, &mut seen, p, "project", "mcp", project_root);
    }

    if include_global {
        let home = home_override.map(Path::to_path_buf).or_else(dirs::home_dir);
        if let Some(base) = home {
            let global_instr = [
                base.join(".claude").join("CLAUDE.md"),
                base.join(".gemini").join("GEMINI.md"),
                base.join(".gemini").join("config").join("GEMINI.md"),
                base.join(".codex").join("AGENTS.md"),
                base.join(".codex").join("AGENTS.override.md"),
            ];
            for gp in global_instr {
                track_file(
                    &mut files,
                    &mut seen,
                    gp,
                    "global",
                    "instructions",
                    project_root,
                );
            }

            scan_rules_dir(
                &mut files,
                &mut seen,
                &base.join(".claude").join("rules"),
                "global",
                &[".md"],
                project_root,
            );

            let global_mcps = [
                base.join(".gemini").join("settings.json"),
                base.join(".gemini").join("config").join("mcp_config.json"),
                base.join(".gemini")
                    .join("antigravity")
                    .join("mcp_config.json"),
                base.join(".claude.json"),
                base.join(".claude").join("settings.json"),
                base.join(".codex").join("config.toml"),
                base.join(".cursor").join("mcp.json"),
            ];
            for mp in global_mcps {
                track_file(&mut files, &mut seen, mp, "global", "mcp", project_root);
            }

            for sr in [
                base.join(".agents").join("skills"),
                base.join(".gemini").join("config").join("skills"),
                base.join(".gemini").join("antigravity").join("skills"),
                base.join(".claude").join("skills"),
                base.join(".codex").join("skills"),
            ] {
                scan_skills_dir(&mut files, &mut seen, &sr, "global", project_root);
            }
        }
    }

    files
}

fn extract_directives(text: &str, source: &str) -> Vec<Directive> {
    static POS_RE: OnceLock<Regex> = OnceLock::new();
    static NEG_RE: OnceLock<Regex> = OnceLock::new();
    static PREFIX_RE: OnceLock<Regex> = OnceLock::new();
    static CLEAN_RE: OnceLock<Regex> = OnceLock::new();
    static WS_RE: OnceLock<Regex> = OnceLock::new();
    static CLAUSE_SPLIT_RE: OnceLock<Regex> = OnceLock::new();

    let pos_re = POS_RE.get_or_init(|| {
        Regex::new(r"(?i)\b(always|use|prefer|must|require|siempre|usa|utiliza|prefiere|debes)\b")
            .unwrap()
    });
    let neg_re = NEG_RE.get_or_init(|| {
        Regex::new(
            r"(?i)\b(never|do not|don't|must not|mustn't|should not|shouldn't|shouldn t|cannot|can't|can t|avoid|forbid|prohibit|nunca|no uses|no utilices|no hagas|no ejecutes|no pongas|no guardes|no subas|evita|prohibido)\b",
        )
        .unwrap()
    });
    let prefix_re = PREFIX_RE.get_or_init(|| Regex::new(r"^([-*+]\s+|\d+\.\s+)").unwrap());
    let clean_re = CLEAN_RE.get_or_init(|| Regex::new(r"[^\p{L}\p{N}\s]").unwrap());
    let ws_re = WS_RE.get_or_init(|| Regex::new(r"\s+").unwrap());
    let clause_split_re = CLAUSE_SPLIT_RE.get_or_init(|| {
        Regex::new(r"(?i)\s*[,;]\s*|\s+(?:and|but|yet|while|whereas|instead of|rather than|y|pero|aunque|en lugar de|en vez de)\s+")
            .unwrap()
    });

    let mut out = Vec::new();
    let mut fence: Option<char> = None;
    let mut in_frontmatter = false;

    for (idx, line) in text.lines().enumerate() {
        let line = if idx == 0 {
            line.trim_start_matches('\u{feff}')
        } else {
            line
        };
        let stripped = line.trim();
        if idx == 0 && stripped == "---" {
            in_frontmatter = true;
            continue;
        }
        if in_frontmatter {
            if stripped == "---" || stripped == "..." {
                in_frontmatter = false;
            }
            continue;
        }

        if let Some(fch) = fence {
            let marker = if fch == '`' { "```" } else { "~~~" };
            if stripped.starts_with(marker) {
                fence = None;
            }
            continue;
        }
        if stripped.starts_with("```") {
            fence = Some('`');
            continue;
        }
        if stripped.starts_with("~~~") {
            fence = Some('~');
            continue;
        }

        if stripped.is_empty() || stripped.starts_with('#') {
            continue;
        }

        let is_indented_code =
            (line.starts_with("    ") || line.starts_with('\t')) && !prefix_re.is_match(stripped);
        if is_indented_code {
            continue;
        }

        let clean = prefix_re.replace(stripped, "").to_string();
        if clean.chars().count() < 8 {
            continue;
        }
        let has_neg = neg_re.is_match(&clean);
        let has_pos = pos_re.is_match(&clean);
        if !has_neg && !has_pos {
            continue;
        }

        let mut push_clause = |clause: &str, polarity: char| {
            let lowered = clause.to_lowercase();
            let stripped_punct = clean_re.replace_all(&lowered, " ");
            let normalized = ws_re.replace_all(&stripped_punct, " ").trim().to_string();
            if !normalized.is_empty() {
                out.push(Directive {
                    source: source.to_string(),
                    line_no: idx + 1,
                    raw: clause.to_string(),
                    polarity,
                    normalized,
                });
            }
        };

        if has_neg && has_pos {
            let parts: Vec<&str> = clause_split_re
                .split(&clean)
                .map(str::trim)
                .filter(|s| s.chars().count() >= 5)
                .collect();
            if parts.len() > 1 {
                for part in parts {
                    let p_neg = neg_re.is_match(part);
                    let p_pos = pos_re.is_match(part);
                    if p_neg {
                        push_clause(part, '-');
                    } else if p_pos {
                        push_clause(part, '+');
                    }
                }
                continue;
            }
        }

        let polarity = if has_neg { '-' } else { '+' };
        push_clause(&clean, polarity);
    }
    out
}

/// Strip `//` line comments, `/* */` block comments, and trailing commas outside JSON strings.
fn strip_jsonc(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    let mut in_string = false;
    let mut escape = false;
    let mut pending_comma = false;

    while let Some(ch) = chars.next() {
        if in_string {
            out.push(ch);
            if escape {
                escape = false;
            } else if ch == '\\' {
                escape = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }

        if ch == '/' {
            if let Some(&next) = chars.peek() {
                if next == '/' {
                    chars.next();
                    for c in chars.by_ref() {
                        if c == '\n' {
                            out.push('\n');
                            break;
                        }
                    }
                    continue;
                }
                if next == '*' {
                    chars.next();
                    while let Some(c) = chars.next() {
                        if c == '*' && chars.peek() == Some(&'/') {
                            chars.next();
                            break;
                        }
                    }
                    continue;
                }
            }
        }

        if ch.is_whitespace() {
            out.push(ch);
            continue;
        }

        if ch == ',' {
            if pending_comma {
                out.push(',');
            }
            pending_comma = true;
            continue;
        }

        if ch == '}' || ch == ']' {
            pending_comma = false;
            out.push(ch);
            continue;
        }

        if pending_comma {
            out.push(',');
            pending_comma = false;
        }

        if ch == '"' {
            in_string = true;
        }
        out.push(ch);
    }

    if pending_comma {
        out.push(',');
    }

    out
}

#[derive(Default)]
struct ParsedMcpConfig {
    servers: Vec<(String, String)>,
    disabled_mcpjson_servers: Vec<String>,
}

fn collect_json_servers(
    obj: &serde_json::Map<String, serde_json::Value>,
    scope: &str,
    out: &mut Vec<(String, String)>,
) {
    for (name, val) in obj {
        let is_disabled = val
            .get("disabled")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if !is_disabled {
            out.push((name.clone(), scope.to_string()));
        }
    }
}

fn collect_disabled_list(val: &serde_json::Value, out: &mut Vec<String>) {
    if let Some(arr) = val.get("disabledMcpjsonServers").and_then(|v| v.as_array()) {
        for item in arr {
            if let Some(s) = item.as_str() {
                out.push(s.to_string());
            }
        }
    }
}

fn extract_mcp_config(cf: &ContextFile) -> Result<ParsedMcpConfig, String> {
    if cf.content.trim().is_empty() {
        return Ok(ParsedMcpConfig::default());
    }
    if cf.path.ends_with(".toml") {
        let val = toml::from_str::<toml::Value>(&cf.content).map_err(|e| {
            format!(
                "Invalid TOML in {}: {}",
                cf.file_name,
                redact_secrets(&e.to_string())
            )
        })?;
        let mut parsed = ParsedMcpConfig::default();
        if let Some(table) = val.get("mcp_servers").and_then(|v| v.as_table()) {
            for (name, srv_val) in table {
                let enabled = srv_val
                    .get("enabled")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true);
                if enabled {
                    parsed.servers.push((name.clone(), cf.scope.clone()));
                }
            }
        }
        return Ok(parsed);
    }

    let cleaned = strip_jsonc(&cf.content);
    let val = serde_json::from_str::<serde_json::Value>(&cleaned).map_err(|e| {
        format!(
            "Invalid JSON/JSONC in {}: {}",
            cf.file_name,
            redact_secrets(&e.to_string())
        )
    })?;
    let mut parsed = ParsedMcpConfig::default();
    collect_disabled_list(&val, &mut parsed.disabled_mcpjson_servers);

    let servers = val.get("mcpServers").or_else(|| val.get("servers"));
    if let Some(obj) = servers.and_then(|v| v.as_object()) {
        collect_json_servers(obj, &cf.scope, &mut parsed.servers);
    }

    if let (Some(projects), Some(proj_root)) = (
        val.get("projects").and_then(|v| v.as_object()),
        cf.project_root.as_ref(),
    ) {
        let canon_root = fs::canonicalize(proj_root).unwrap_or_else(|_| proj_root.clone());
        for (proj_key, proj_val) in projects {
            let key_path = Path::new(proj_key);
            let matches = key_path == proj_root.as_path()
                || fs::canonicalize(key_path)
                    .map(|c| c == canon_root)
                    .unwrap_or(false);
            if matches {
                collect_disabled_list(proj_val, &mut parsed.disabled_mcpjson_servers);
                if let Some(obj) = proj_val.get("mcpServers").and_then(|v| v.as_object()) {
                    collect_json_servers(obj, "project", &mut parsed.servers);
                }
            }
        }
    }

    Ok(parsed)
}

fn directive_scopes(group_name: &str, normalized: &str) -> HashSet<&'static str> {
    static FILE_SCOPE_RES: OnceLock<Vec<(&'static str, Regex)>> = OnceLock::new();
    static ARTIFACT_SCOPE_RES: OnceLock<Vec<(&'static str, Regex)>> = OnceLock::new();

    let mut scopes = HashSet::new();
    if group_name == "response_language" {
        let artifact_res = ARTIFACT_SCOPE_RES.get_or_init(|| {
            [
                (
                    "comments",
                    r"\b(comment|comments|comentario|comentarios|docstring|docstrings)\b",
                ),
                ("commits", r"\b(commit|commits)\b"),
                ("docs", r"\b(docs|documentation|documentación|readme)\b"),
                (
                    "identifiers",
                    r"\b(identifier|identifiers|variable|variables|naming)\b",
                ),
                ("logs", r"\b(log|logs|error message|error messages)\b"),
            ]
            .into_iter()
            .map(|(k, p)| (k, Regex::new(p).unwrap()))
            .collect()
        });
        for (label, re) in artifact_res {
            if re.is_match(normalized) {
                scopes.insert(*label);
            }
        }
        if scopes.is_empty() {
            scopes.insert("response");
        }
        return scopes;
    }

    let file_res = FILE_SCOPE_RES.get_or_init(|| {
        [
            ("yaml", r"\b(yaml|yml)\b"),
            ("makefile", r"\b(makefile|makefiles)\b"),
            ("python", r"\b(python|py)\b"),
            ("go", r"\b(go|golang)\b"),
            ("rust", r"\b(rust|rs)\b"),
            ("json", r"\b(json|jsonc)\b"),
            ("toml", r"\btoml\b"),
            ("markdown", r"\b(markdown|md)\b"),
            ("html", r"\bhtml\b"),
            ("css", r"\b(css|scss)\b"),
            ("sql", r"\bsql\b"),
            ("shell", r"\b(shell|bash|sh)\b"),
            ("js", r"\b(javascript|typescript|js|ts)\b"),
        ]
        .into_iter()
        .map(|(k, p)| (k, Regex::new(p).unwrap()))
        .collect()
    });
    for (label, re) in file_res {
        if re.is_match(normalized) {
            scopes.insert(*label);
        }
    }
    if scopes.is_empty() {
        scopes.insert("general");
    }
    scopes
}

fn has_overlapping_scope(
    matched: &HashMap<&str, Vec<(&Directive, HashSet<&'static str>)>>,
) -> bool {
    let entries: Vec<(&&str, HashSet<&'static str>)> = matched
        .iter()
        .map(|(opt, items)| {
            let mut union = HashSet::new();
            for (_, s) in items {
                union.extend(s.iter().copied());
            }
            (opt, union)
        })
        .collect();

    for i in 0..entries.len() {
        for j in (i + 1)..entries.len() {
            if !entries[i].1.is_disjoint(&entries[j].1) {
                return true;
            }
        }
    }
    false
}

fn heavy_mcp_hint(name: &str) -> (usize, Option<&'static str>) {
    let lower = name.to_lowercase();
    let table: &[(&str, usize, &str)] = &[
        (
            "github",
            4500,
            "Consider using `gh` CLI in shell instead of loading full GitHub MCP schemas.",
        ),
        (
            "playwright",
            3800,
            "Playwright MCP exposes many browser tools; enable only in UI-testing projects.",
        ),
        (
            "figma",
            3200,
            "Figma MCP schemas are large; scope to design/frontend projects.",
        ),
        (
            "notion",
            2800,
            "Notion MCP adds significant schema overhead on every turn.",
        ),
        (
            "linear",
            2400,
            "Consider `linear` CLI or project-scoped MCP instead of global.",
        ),
        (
            "filesystem",
            1800,
            "Most coding agents already have native file tools; filesystem MCP is often redundant.",
        ),
    ];
    for (pat, cost, hint) in table {
        if lower.contains(pat) {
            return (*cost, Some(*hint));
        }
    }
    (DEFAULT_MCP_OVERHEAD, None)
}

fn invalid_config_finding(cfg_path: &Path, msg: String) -> Finding {
    Finding {
        severity: "warning".into(),
        code: "INVALID_CONFIG".into(),
        message: msg,
        files: vec![cfg_path.to_string_lossy().into_owned()],
    }
}

pub fn load_project_config_checked(project_root: &Path) -> (ProjectConfig, Option<Finding>) {
    let cfg_path = project_root.join(".contextlint.toml");
    let Ok(sym_meta) = fs::symlink_metadata(&cfg_path) else {
        return (ProjectConfig::default(), None);
    };
    let meta = match fs::metadata(&cfg_path) {
        Ok(m) => m,
        Err(err) => {
            let msg = if sym_meta.file_type().is_symlink() {
                format!("Invalid .contextlint.toml: broken symlink ({})", err)
            } else {
                format!("Cannot read .contextlint.toml: {}", err)
            };
            return (
                ProjectConfig::default(),
                Some(invalid_config_finding(&cfg_path, msg)),
            );
        }
    };
    if !meta.is_file() {
        return (
            ProjectConfig::default(),
            Some(invalid_config_finding(
                &cfg_path,
                "Invalid .contextlint.toml: expected a regular file".into(),
            )),
        );
    }
    if meta.len() > MAX_FILE_BYTES {
        return (
            ProjectConfig::default(),
            Some(invalid_config_finding(
                &cfg_path,
                format!(
                    "Invalid .contextlint.toml: file size ({} bytes) exceeds {} byte limit",
                    meta.len(),
                    MAX_FILE_BYTES
                ),
            )),
        );
    }
    let content = match fs::read(&cfg_path) {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(err) => {
            return (
                ProjectConfig::default(),
                Some(invalid_config_finding(
                    &cfg_path,
                    format!("Cannot read .contextlint.toml: {}", err),
                )),
            );
        }
    };
    match toml::from_str::<ProjectConfig>(&content) {
        Ok(cfg) => (cfg, None),
        Err(err) => (
            ProjectConfig::default(),
            Some(invalid_config_finding(
                &cfg_path,
                format!("Invalid TOML in .contextlint.toml: {}", err),
            )),
        ),
    }
}

#[allow(dead_code)]
pub fn load_project_config(project_root: &Path) -> ProjectConfig {
    load_project_config_checked(project_root).0
}

pub fn validate_project_config(project_root: &Path) -> Option<Finding> {
    load_project_config_checked(project_root).1
}

fn infer_kind_from_path(p: &str) -> &'static str {
    if p.contains("/.agents/skills/")
        || p.contains("/.claude/skills/")
        || p.contains("/.codex/skills/")
        || p.contains("/.gemini/config/skills/")
        || p.contains("/.gemini/antigravity/skills/")
        || p.ends_with("/SKILL.md")
        || p == "SKILL.md"
    {
        "skill"
    } else if p.ends_with("/.mcp.json")
        || p == ".mcp.json"
        || p.ends_with("/.claude.json")
        || p.ends_with("/.claude/settings.json")
        || p.ends_with("/.vscode/mcp.json")
        || p.ends_with("/.cursor/mcp.json")
        || p.ends_with("/.codex/config.toml")
        || p.ends_with("/.gemini/settings.json")
        || p.ends_with("/.gemini/config/mcp_config.json")
        || p.ends_with("/.gemini/antigravity/mcp_config.json")
    {
        "mcp"
    } else {
        "instructions"
    }
}

fn agents_for_path(path_str: &str, kind: &str) -> Vec<Agent> {
    let p = path_str.replace('\\', "/");
    let effective_kind = if kind == "broken_symlink" {
        infer_kind_from_path(&p)
    } else {
        kind
    };
    match effective_kind {
        "skill" => {
            if p.contains("/.agents/skills/") {
                Agent::ALL.to_vec()
            } else if p.contains("/.claude/skills/") {
                vec![Agent::Claude]
            } else if p.contains("/.codex/skills/") {
                vec![Agent::Codex]
            } else if p.contains("/.gemini/config/skills/") {
                vec![Agent::Gemini]
            } else if p.contains("/.gemini/antigravity/skills/") {
                vec![Agent::Antigravity]
            } else {
                Vec::new()
            }
        }
        "mcp" => {
            if p.ends_with("/.mcp.json")
                || p == ".mcp.json"
                || p.ends_with("/.claude.json")
                || p.ends_with("/.claude/settings.json")
            {
                vec![Agent::Claude]
            } else if p.ends_with("/.vscode/mcp.json") {
                vec![Agent::Copilot]
            } else if p.ends_with("/.cursor/mcp.json") {
                vec![Agent::Cursor]
            } else if p.ends_with("/.codex/config.toml") {
                vec![Agent::Codex]
            } else if p.ends_with("/.gemini/settings.json")
                || p.ends_with("/.gemini/config/mcp_config.json")
            {
                vec![Agent::Gemini]
            } else if p.ends_with("/.gemini/antigravity/mcp_config.json") {
                vec![Agent::Antigravity]
            } else {
                Vec::new()
            }
        }
        _ => {
            if p.ends_with("/CLAUDE.md")
                || p == "CLAUDE.md"
                || p.ends_with("/CLAUDE.local.md")
                || p == "CLAUDE.local.md"
                || p.contains("/.claude/rules/")
            {
                vec![Agent::Claude]
            } else if p.ends_with("/.codex/AGENTS.md") || p.ends_with("/.codex/AGENTS.override.md")
            {
                vec![Agent::Codex]
            } else if p.ends_with("/AGENTS.md")
                || p == "AGENTS.md"
                || p.ends_with("/AGENTS.override.md")
                || p == "AGENTS.override.md"
            {
                vec![
                    Agent::Codex,
                    Agent::Cursor,
                    Agent::Copilot,
                    Agent::Antigravity,
                ]
            } else if p.ends_with("/GEMINI.md") || p == "GEMINI.md" {
                vec![Agent::Gemini, Agent::Antigravity]
            } else if p.ends_with("/.cursorrules")
                || p == ".cursorrules"
                || p.contains("/.cursor/rules/")
            {
                vec![Agent::Cursor]
            } else if p.ends_with("/.github/copilot-instructions.md")
                || p.contains("/.github/instructions/")
            {
                vec![Agent::Copilot]
            } else {
                Vec::new()
            }
        }
    }
}

fn agent_mask_for_context_file(cf: &ContextFile) -> u8 {
    let mut mask = 0u8;
    for a in agents_for_path(&cf.path, &cf.kind) {
        mask |= a.bit();
    }
    for alias in &cf.aliases {
        for a in agents_for_path(alias, &cf.kind) {
            mask |= a.bit();
        }
    }
    mask
}

#[derive(Debug, Default)]
struct SkillMeta {
    has_frontmatter: bool,
    name: Option<String>,
    description: Option<String>,
}

fn unquote_yaml(val: &str) -> String {
    let t = val.trim();
    if t.len() >= 2
        && ((t.starts_with('"') && t.ends_with('"')) || (t.starts_with('\'') && t.ends_with('\'')))
    {
        t[1..t.len() - 1].to_string()
    } else {
        t.to_string()
    }
}

fn parse_skill_frontmatter(content: &str) -> SkillMeta {
    let mut lines = content.lines();
    let Some(first) = lines.next() else {
        return SkillMeta::default();
    };
    if first.trim_start_matches('\u{feff}').trim() != "---" {
        return SkillMeta::default();
    }

    let mut meta = SkillMeta {
        has_frontmatter: true,
        name: None,
        description: None,
    };
    let mut current_key: Option<&str> = None;
    let mut buf: Vec<String> = Vec::new();

    let flush_key = |key: &mut Option<&str>, buf: &mut Vec<String>, meta: &mut SkillMeta| {
        if let Some(k) = key.take() {
            let joined = buf.join(" ").trim().to_string();
            if !joined.is_empty() {
                match k {
                    "name" => meta.name = Some(joined),
                    "description" => meta.description = Some(joined),
                    _ => {}
                }
            }
            buf.clear();
        }
    };

    for line in lines {
        let trimmed = line.trim();
        if trimmed == "---" || trimmed == "..." {
            flush_key(&mut current_key, &mut buf, &mut meta);
            break;
        }
        let is_indented = line.starts_with(' ') || line.starts_with('\t');
        if is_indented && current_key.is_some() {
            if !trimmed.is_empty() {
                buf.push(trimmed.to_string());
            }
            continue;
        }
        flush_key(&mut current_key, &mut buf, &mut meta);

        if let Some((k, v)) = trimmed.split_once(':') {
            let key = k.trim();
            let val = v.trim();
            if key == "name" || key == "description" {
                if val.is_empty() || val == "|" || val == ">" || val == "|-" || val == ">-" {
                    current_key = Some(if key == "name" { "name" } else { "description" });
                } else {
                    let unquoted = unquote_yaml(val);
                    if !unquoted.is_empty() {
                        if key == "name" {
                            meta.name = Some(unquoted);
                        } else {
                            meta.description = Some(unquoted);
                        }
                    }
                }
            }
        }
    }
    flush_key(&mut current_key, &mut buf, &mut meta);
    meta
}

fn skill_metadata_tokens(meta: &SkillMeta) -> usize {
    let mut parts = Vec::new();
    if let Some(n) = &meta.name {
        parts.push(n.as_str());
    }
    if let Some(d) = &meta.description {
        parts.push(d.as_str());
    }
    if parts.is_empty() {
        80
    } else {
        estimate_tokens(&parts.join(": "))
    }
}

fn is_inside_env_placeholder(line: &str, byte_idx: usize) -> bool {
    let before = &line[..byte_idx];
    let Some(open) = before.rfind("${") else {
        return false;
    };
    if before[open + 2..].contains('}') {
        return false;
    }
    let after = &line[byte_idx..];
    match (after.find('}'), after.find("${")) {
        (Some(close_idx), Some(next_open_idx)) => close_idx < next_open_idx,
        (Some(_), None) => true,
        _ => false,
    }
}

fn is_secret_uri_ref(line: &str, byte_idx: usize) -> bool {
    let before = &line[..byte_idx];
    let token_start = before
        .rfind(|c: char| c.is_whitespace() || c == '"' || c == '\'' || c == '=' || c == '`')
        .map(|i| i + before[i..].chars().next().map_or(1, char::len_utf8))
        .unwrap_or(0);
    before[token_start..].contains("secret://")
}

fn secret_regex() -> &'static Regex {
    static SECRET_RE: OnceLock<Regex> = OnceLock::new();
    SECRET_RE.get_or_init(|| {
        Regex::new(
            r"(?:^|[^A-Za-z0-9_])((?:sk-ant-|sk-|ghp_|gho_|github_pat_|AIza|xoxb-|xoxp-|AKIA)[A-Za-z0-9_-]{10,})",
        )
        .unwrap()
    })
}

fn redact_secrets(text: &str) -> String {
    let re = secret_regex();
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    for cap in re.captures_iter(text) {
        let Some(m) = cap.get(1) else {
            continue;
        };
        if is_inside_env_placeholder(text, m.start()) || is_secret_uri_ref(text, m.start()) {
            continue;
        }
        out.push_str(&text[last..m.start()]);
        out.push_str("[REDACTED]");
        last = m.end();
    }
    if last == 0 {
        return text.to_string();
    }
    out.push_str(&text[last..]);
    out
}

fn format_snippet(raw: &str, max_chars: usize) -> String {
    redact_secrets(raw).chars().take(max_chars).collect()
}

fn scan_exposed_secrets(files: &[&ContextFile], findings: &mut Vec<Finding>) {
    let secret_re = secret_regex();

    for cf in files {
        if !secret_re.is_match(&cf.content) {
            continue;
        }
        for (idx, line) in cf.content.lines().enumerate() {
            for cap in secret_re.captures_iter(line) {
                let Some(m) = cap.get(1) else {
                    continue;
                };
                if is_inside_env_placeholder(line, m.start()) || is_secret_uri_ref(line, m.start())
                {
                    continue;
                }
                findings.push(Finding {
                    severity: "error".into(),
                    code: "EXPOSED_SECRET".into(),
                    message: format!(
                        "Potential exposed credential detected in {}:{}. Store secrets in agent-vault (secret://...) or environment variables (${{...}}) instead.",
                        cf.file_name,
                        idx + 1
                    ),
                    files: vec![format!("{}:{}", cf.path, idx + 1)],
                });
                break;
            }
        }
    }
}

fn extract_disabled_rules(content: &str) -> HashSet<String> {
    static DISABLE_RE: OnceLock<Regex> = OnceLock::new();
    let re = DISABLE_RE
        .get_or_init(|| Regex::new(r"<!--\s*context-lint-disable\s+([^>]+?)\s*-->").unwrap());
    let mut disabled = HashSet::new();
    let mut fence: Option<char> = None;
    let mut in_frontmatter = false;

    for (idx, line) in content.lines().enumerate() {
        let stripped = line.trim();
        if idx == 0 && stripped.trim_start_matches('\u{feff}').trim() == "---" {
            in_frontmatter = true;
            continue;
        }
        if in_frontmatter {
            if stripped == "---" || stripped == "..." {
                in_frontmatter = false;
            }
            continue;
        }
        if let Some(fch) = fence {
            let marker = if fch == '`' { "```" } else { "~~~" };
            if stripped.starts_with(marker) {
                fence = None;
            }
            continue;
        }
        if stripped.starts_with("```") {
            fence = Some('`');
            continue;
        }
        if stripped.starts_with("~~~") {
            fence = Some('~');
            continue;
        }
        if line.starts_with("    ") || line.starts_with('\t') {
            continue;
        }

        for cap in re.captures_iter(line) {
            if let Some(list) = cap.get(1) {
                for item in list.as_str().split(|c: char| c == ',' || c.is_whitespace()) {
                    let code = item.trim().to_uppercase();
                    if !code.is_empty() {
                        disabled.insert(code);
                    }
                }
            }
        }
    }
    disabled
}

fn split_file_ref<'a>(file_ref: &'a str, known_paths: &HashSet<&str>) -> (&'a str, Option<usize>) {
    if known_paths.contains(file_ref) {
        return (file_ref, None);
    }
    if let Some((prefix, suffix)) = file_ref.rsplit_once(':') {
        if !suffix.is_empty() && suffix.chars().all(|c| c.is_ascii_digit()) {
            if let Ok(line) = suffix.parse::<usize>() {
                return (prefix, Some(line));
            }
        }
    }
    (file_ref, None)
}

fn is_root_project_instruction(cf: &ContextFile, expected_name: &str) -> bool {
    if cf.kind != "instructions" || cf.scope != "project" || cf.file_name != expected_name {
        return false;
    }
    match &cf.project_root {
        Some(root) => Path::new(&cf.path) == root.join(expected_name),
        None => cf.path == expected_name,
    }
}

fn atomic_symlink(target: &str, link_path: &Path) -> Result<(), String> {
    let parent = link_path.parent().unwrap_or_else(|| Path::new("."));
    let tmp_name = format!(
        ".{}.tmp.{}",
        link_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("context-lint"),
        std::process::id()
    );
    let tmp_path = parent.join(tmp_name);
    let _ = fs::remove_file(&tmp_path);

    #[cfg(unix)]
    std::os::unix::fs::symlink(target, &tmp_path)
        .map_err(|e| format!("Failed to create symlink {}: {}", tmp_path.display(), e))?;

    #[cfg(windows)]
    std::os::windows::fs::symlink_file(target, &tmp_path)
        .map_err(|e| format!("Failed to create symlink {}: {}", tmp_path.display(), e))?;

    if let Err(e) = fs::rename(&tmp_path, link_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!(
            "Failed to replace {} with symlink: {}",
            link_path.display(),
            e
        ));
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FixStatus {
    NoDualRoot,
    Fixed {
        claude_path: PathBuf,
        agents_path: PathBuf,
    },
    DryRun {
        claude_path: PathBuf,
        agents_path: PathBuf,
    },
    ContentDiffers {
        claude_path: PathBuf,
        agents_path: PathBuf,
    },
}

pub fn fix_dual_root_instructions(
    files: &[ContextFile],
    dry_run: bool,
) -> Result<FixStatus, String> {
    let proj_claude = files
        .iter()
        .find(|f| is_root_project_instruction(f, "CLAUDE.md"));
    let proj_agents = files
        .iter()
        .find(|f| is_root_project_instruction(f, "AGENTS.md"));

    let (Some(cf), Some(af)) = (proj_claude, proj_agents) else {
        return Ok(FixStatus::NoDualRoot);
    };
    if cf.is_symlink || af.is_symlink {
        return Ok(FixStatus::NoDualRoot);
    }

    let claude_path = PathBuf::from(&cf.path);
    let agents_path = PathBuf::from(&af.path);

    let claude_norm = cf.content.replace("\r\n", "\n");
    let agents_norm = af.content.replace("\r\n", "\n");
    if claude_norm.trim() != agents_norm.trim() {
        return Ok(FixStatus::ContentDiffers {
            claude_path,
            agents_path,
        });
    }

    if dry_run {
        return Ok(FixStatus::DryRun {
            claude_path,
            agents_path,
        });
    }

    atomic_symlink("AGENTS.md", &claude_path)?;

    Ok(FixStatus::Fixed {
        claude_path,
        agents_path,
    })
}

#[allow(dead_code)]
pub fn analyze_context(
    files: &[ContextFile],
    max_tokens_warn: usize,
    max_tokens_err: usize,
) -> LintReport {
    analyze_context_with_options(
        files,
        &AnalyzeOptions {
            max_tokens_warn,
            max_tokens_err,
            agent: None,
            ignore_rules: Vec::new(),
        },
    )
}

pub fn analyze_context_with_options(files: &[ContextFile], opts: &AnalyzeOptions) -> LintReport {
    analyze_context_internal(files, opts, None)
}

pub fn analyze_context_with_config_finding(
    files: &[ContextFile],
    opts: &AnalyzeOptions,
    cfg_finding: Option<Finding>,
) -> LintReport {
    analyze_context_internal(files, opts, Some(cfg_finding))
}

fn analyze_context_internal(
    files: &[ContextFile],
    opts: &AnalyzeOptions,
    preloaded_cfg_finding: Option<Option<Finding>>,
) -> LintReport {
    let filtered_refs: Vec<&ContextFile> = match opts.agent {
        Some(target) => {
            let bit = target.bit();
            files
                .iter()
                .filter(|cf| (agent_mask_for_context_file(cf) & bit) != 0)
                .collect()
        }
        None => files.iter().collect(),
    };

    let mut findings = Vec::new();
    match preloaded_cfg_finding {
        Some(Some(cfg_finding)) => findings.push(cfg_finding),
        Some(None) => {}
        None => {
            if let Some(root) = files.iter().find_map(|f| f.project_root.as_deref()) {
                if let Some(cfg_finding) = validate_project_config(root) {
                    findings.push(cfg_finding);
                }
            }
        }
    }
    let mut directives = Vec::new();
    let mut mcp_summary = Vec::new();

    let instr_files: Vec<&ContextFile> = filtered_refs
        .iter()
        .copied()
        .filter(|f| f.kind == "instructions")
        .collect();
    let skill_files: Vec<&ContextFile> = filtered_refs
        .iter()
        .copied()
        .filter(|f| f.kind == "skill")
        .collect();
    let mcp_files: Vec<&ContextFile> = filtered_refs
        .iter()
        .copied()
        .filter(|f| f.kind == "mcp")
        .collect();

    for cf in filtered_refs
        .iter()
        .copied()
        .filter(|f| f.kind == "broken_symlink")
    {
        findings.push(Finding {
            severity: "warning".into(),
            code: "BROKEN_SYMLINK".into(),
            message: format!("Broken symlink: {} (target does not exist).", cf.path),
            files: vec![cf.path.clone()],
        });
    }

    for cf in &instr_files {
        if cf.est_tokens >= opts.max_tokens_err {
            findings.push(Finding {
                severity: "error".into(),
                code: "BLOAT_ERR".into(),
                message: format!(
                    "{} ({}) is very large ({} est. tokens, {} lines). Split or move details to skills.",
                    cf.file_name, cf.scope, cf.est_tokens, cf.lines
                ),
                files: vec![cf.path.clone()],
            });
        } else if cf.est_tokens >= opts.max_tokens_warn {
            findings.push(Finding {
                severity: "warning".into(),
                code: "BLOAT_WARN".into(),
                message: format!(
                    "{} ({}) exceeds recommended {} tokens ({} est. tokens, {} lines).",
                    cf.file_name, cf.scope, opts.max_tokens_warn, cf.est_tokens, cf.lines
                ),
                files: vec![cf.path.clone()],
            });
        }
        directives.extend(extract_directives(&cf.content, &cf.path));
    }

    scan_exposed_secrets(&instr_files, &mut findings);
    scan_exposed_secrets(&skill_files, &mut findings);
    scan_exposed_secrets(&mcp_files, &mut findings);

    let mut skill_meta_tokens_by_path: HashMap<&str, usize> = HashMap::new();
    let mut skills_by_name: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut total_skill_meta_tokens = 0usize;

    for sf in &skill_files {
        let meta = parse_skill_frontmatter(&sf.content);
        let tok = skill_metadata_tokens(&meta);
        total_skill_meta_tokens += tok;
        skill_meta_tokens_by_path.insert(sf.path.as_str(), tok);

        if !meta.has_frontmatter || meta.name.is_none() || meta.description.is_none() {
            let mut missing = Vec::new();
            if meta.name.is_none() {
                missing.push("name");
            }
            if meta.description.is_none() {
                missing.push("description");
            }
            let msg = if !meta.has_frontmatter {
                format!(
                    "Skill {} is missing YAML frontmatter (requires name and description).",
                    sf.path
                )
            } else {
                format!(
                    "Skill {} is missing frontmatter field(s): {}.",
                    sf.path,
                    missing.join(", ")
                )
            };
            findings.push(Finding {
                severity: "warning".into(),
                code: "SKILL_FRONTMATTER".into(),
                message: msg,
                files: vec![sf.path.clone()],
            });
        }

        if let Some(name) = meta.name {
            skills_by_name
                .entry(name.trim().to_lowercase())
                .or_default()
                .push(sf.path.clone());
        }
    }

    for (name, paths) in skills_by_name {
        if paths.len() > 1 {
            findings.push(Finding {
                severity: "warning".into(),
                code: "DUP_SKILL".into(),
                message: format!(
                    "Duplicate skill '{}' found in {} skill directories.",
                    name,
                    paths.len()
                ),
                files: paths,
            });
        }
    }

    let proj_claude = instr_files
        .iter()
        .find(|f| is_root_project_instruction(f, "CLAUDE.md"));
    let proj_agents = instr_files
        .iter()
        .find(|f| is_root_project_instruction(f, "AGENTS.md"));
    if let (Some(cf), Some(af)) = (proj_claude, proj_agents) {
        if !cf.is_symlink && !af.is_symlink {
            findings.push(Finding {
                severity: "warning".into(),
                code: "DUAL_ROOT_INSTRUCTIONS".into(),
                message: "Both CLAUDE.md and AGENTS.md exist as separate files. Symlink or reference one from the other to avoid drift.".into(),
                files: vec![cf.path.clone(), af.path.clone()],
            });
        }
    }

    static CUE_PREFIX_RE: OnceLock<Regex> = OnceLock::new();
    let cue_prefix_re = CUE_PREFIX_RE.get_or_init(|| {
        Regex::new(
            r"^(?:(?:always|never|do not|don t|must not|mustn t|should not|shouldn t|cannot|can t|use|prefer|must|require|avoid|forbid|prohibit|siempre|nunca|usa|utiliza|prefiere|debes|no uses|no utilices|no hagas|no ejecutes|no pongas|no guardes|no subas|evita|prohibido)\s+)+",
        )
        .unwrap()
    });
    let mut seen_norm: HashMap<String, &Directive> = HashMap::new();
    let mut core_entries: Vec<(&Directive, String)> = Vec::new();
    for d in &directives {
        let core = cue_prefix_re.replace(&d.normalized, "").to_string();
        if core.chars().count() < 12 {
            continue;
        }
        if let Some(&prev) = seen_norm.get(&core) {
            if prev.polarity == d.polarity {
                if prev.source != d.source {
                    findings.push(Finding {
                        severity: "info".into(),
                        code: "DUP_RULE".into(),
                        message: format!(
                            "Duplicate rule in two files: \"{}\"",
                            format_snippet(&d.raw, 70)
                        ),
                        files: vec![
                            format!("{}:{}", prev.source, prev.line_no),
                            format!("{}:{}", d.source, d.line_no),
                        ],
                    });
                }
            } else if prev.source != d.source || prev.line_no != d.line_no {
                findings.push(Finding {
                    severity: "error".into(),
                    code: "CONFLICT_POLARITY".into(),
                    message: format!(
                        "Conflicting rules on same instruction: \"{}\" vs \"{}\"",
                        format_snippet(&prev.raw, 55),
                        format_snippet(&d.raw, 55)
                    ),
                    files: vec![
                        format!("{}:{}", prev.source, prev.line_no),
                        format!("{}:{}", d.source, d.line_no),
                    ],
                });
            }
        } else {
            seen_norm.insert(core.clone(), d);
        }
        core_entries.push((d, core));
    }

    let core_tokens: Vec<HashSet<&str>> = core_entries
        .iter()
        .map(|(_, core)| core.split_whitespace().collect())
        .collect();

    for i in 0..core_entries.len() {
        let tokens_i = &core_tokens[i];
        if tokens_i.len() < 4 {
            continue;
        }
        let (d1, core1) = &core_entries[i];
        for j in (i + 1)..core_entries.len() {
            let tokens_j = &core_tokens[j];
            if tokens_j.len() < 4 {
                continue;
            }
            let min_len = tokens_i.len().min(tokens_j.len());
            let max_len = tokens_i.len().max(tokens_j.len());
            if min_len * 4 < max_len * 3 {
                continue;
            }
            let (d2, core2) = &core_entries[j];
            if d1.source == d2.source || d1.polarity != d2.polarity || core1 == core2 {
                continue;
            }
            let inter = tokens_i.intersection(tokens_j).count();
            let union = tokens_i.len() + tokens_j.len() - inter;
            if union > 0 {
                let sim = inter as f64 / union as f64;
                if sim >= 0.75 {
                    findings.push(Finding {
                        severity: "warning".into(),
                        code: "NEAR_DUP_RULE".into(),
                        message: format!(
                            "Near-duplicate rule ({:.0}% similarity) in two files: \"{}\" vs \"{}\"",
                            sim * 100.0,
                            format_snippet(&d1.raw, 50),
                            format_snippet(&d2.raw, 50)
                        ),
                        files: vec![
                            format!("{}:{}", d1.source, d1.line_no),
                            format!("{}:{}", d2.source, d2.line_no),
                        ],
                    });
                }
            }
        }
    }

    struct CompiledGroup {
        name: &'static str,
        options: Vec<(&'static str, Vec<Regex>)>,
    }

    static EXCLUSIVE_GROUPS: OnceLock<Vec<CompiledGroup>> = OnceLock::new();
    let exclusive_groups = EXCLUSIVE_GROUPS.get_or_init(|| {
        type RawGroup<'a> = (&'a str, &'a [(&'a str, &'a [&'a str])]);
        let raw: &[RawGroup<'static>] = &[
            (
                "package_manager",
                &[
                    ("npm", &["npm"]),
                    ("pnpm", &["pnpm"]),
                    ("yarn", &["yarn"]),
                    ("bun", &["bun"]),
                ],
            ),
            (
                "python_env",
                &[
                    ("uv", &["uv", "uvx"]),
                    ("poetry", &["poetry"]),
                    ("pipenv", &["pipenv"]),
                ],
            ),
            (
                "indentation",
                &[
                    ("tabs", &["tabs", "tab indentation"]),
                    ("spaces", &["spaces", "2 spaces", "4 spaces"]),
                ],
            ),
            (
                "response_language",
                &[
                    ("spanish", &["spanish", "español", "castellano"]),
                    ("english", &["english", "inglés"]),
                ],
            ),
            (
                "js_typing",
                &[
                    ("typescript", &["typescript"]),
                    ("javascript", &["plain javascript", "vanilla javascript"]),
                ],
            ),
        ];
        raw.iter()
            .map(|(name, opts)| CompiledGroup {
                name,
                options: opts
                    .iter()
                    .map(|(opt_name, kws)| {
                        let regexes = kws
                            .iter()
                            .map(|kw| Regex::new(&format!(r"\b{}\b", regex::escape(kw))).unwrap())
                            .collect();
                        (*opt_name, regexes)
                    })
                    .collect(),
            })
            .collect()
    });

    static NPM_NON_MANAGER_RE: OnceLock<Regex> = OnceLock::new();
    let npm_non_manager_re = NPM_NON_MANAGER_RE.get_or_init(|| {
        Regex::new(r"\bnpm\s+(?:audit|publish|login|logout|registry|token|whoami|view|info|pack)\b")
            .unwrap()
    });

    let pos_directives: Vec<&Directive> = directives.iter().filter(|d| d.polarity == '+').collect();
    let file_scopes_by_dir: Vec<HashSet<&'static str>> = pos_directives
        .iter()
        .map(|d| directive_scopes("file", &d.normalized))
        .collect();
    let resp_scopes_by_dir: Vec<HashSet<&'static str>> = pos_directives
        .iter()
        .map(|d| directive_scopes("response_language", &d.normalized))
        .collect();

    for group in exclusive_groups {
        let mut matched: HashMap<&str, Vec<(&Directive, HashSet<&'static str>)>> = HashMap::new();
        for (idx, &d) in pos_directives.iter().enumerate() {
            let text_for_group;
            let target_text = if group.name == "package_manager" {
                text_for_group = npm_non_manager_re
                    .replace_all(&d.normalized, "")
                    .into_owned();
                text_for_group.as_str()
            } else {
                d.normalized.as_str()
            };

            let scopes = if group.name == "response_language" {
                &resp_scopes_by_dir[idx]
            } else {
                &file_scopes_by_dir[idx]
            };
            for (opt_name, regexes) in &group.options {
                if regexes.iter().any(|r| r.is_match(target_text)) {
                    matched
                        .entry(opt_name)
                        .or_default()
                        .push((d, scopes.clone()));
                }
            }
        }
        if matched.len() > 1 && has_overlapping_scope(&matched) {
            let mut choices: Vec<&str> = matched.keys().copied().collect();
            choices.sort();
            let refs: Vec<String> = choices
                .iter()
                .filter_map(|c| matched.get(c).and_then(|v| v.first()))
                .map(|(d, _)| format!("{}:{}", d.source, d.line_no))
                .collect();
            findings.push(Finding {
                severity: "error".into(),
                code: format!("CONFLICT_{}", group.name.to_uppercase()),
                message: format!(
                    "Conflicting {} preferences across instructions: {}.",
                    group.name,
                    choices.join(", ")
                ),
                files: refs,
            });
        }
    }

    let mut total_mcp_tokens = 0usize;
    let mut parsed_mcps: Vec<(&ContextFile, ParsedMcpConfig)> = Vec::new();
    let mut disabled_servers: HashSet<String> = HashSet::new();

    for mf in &mcp_files {
        match extract_mcp_config(mf) {
            Ok(parsed) => {
                for d in &parsed.disabled_mcpjson_servers {
                    disabled_servers.insert(d.clone());
                }
                parsed_mcps.push((mf, parsed));
            }
            Err(err_msg) => {
                findings.push(Finding {
                    severity: "warning".into(),
                    code: "INVALID_MCP_CONFIG".into(),
                    message: err_msg,
                    files: vec![mf.path.clone()],
                });
            }
        }
    }

    for (mf, parsed) in parsed_mcps {
        let is_claude_mcpjson = mf.file_name == ".mcp.json";
        for (srv, srv_scope) in parsed.servers {
            if is_claude_mcpjson && disabled_servers.contains(&srv) {
                continue;
            }
            let (est, hint) = heavy_mcp_hint(&srv);
            total_mcp_tokens += est;
            mcp_summary.push(McpServerInfo {
                server: srv.clone(),
                scope: srv_scope.clone(),
                est_tokens: est,
                file: mf.path.clone(),
            });
            if let Some(advice) = hint {
                if srv_scope == "global" {
                    findings.push(Finding {
                        severity: "warning".into(),
                        code: "HEAVY_GLOBAL_MCP".into(),
                        message: format!(
                            "Global MCP server '{}' adds ~{} est. tokens per session. {}",
                            srv, est, advice
                        ),
                        files: vec![mf.path.clone()],
                    });
                }
            }
        }
    }

    let total_instr_tokens: usize = instr_files.iter().map(|f| f.est_tokens).sum();

    let instr_masks: Vec<u8> = instr_files
        .iter()
        .map(|cf| agent_mask_for_context_file(cf))
        .collect();
    let skill_masks: Vec<u8> = skill_files
        .iter()
        .map(|sf| agent_mask_for_context_file(sf))
        .collect();
    let mcp_masks_by_file: HashMap<&str, u8> = mcp_files
        .iter()
        .map(|mf| (mf.path.as_str(), agent_mask_for_context_file(mf)))
        .collect();

    let mut per_agent = BTreeMap::new();
    for agent in Agent::ALL {
        if let Some(target) = opts.agent {
            if agent != target {
                continue;
            }
        }
        let bit = agent.bit();
        let a_instr: Vec<&&ContextFile> = instr_files
            .iter()
            .zip(&instr_masks)
            .filter(|(_, m)| (*m & bit) != 0)
            .map(|(cf, _)| cf)
            .collect();
        let a_skills: Vec<&&ContextFile> = skill_files
            .iter()
            .zip(&skill_masks)
            .filter(|(_, m)| (*m & bit) != 0)
            .map(|(sf, _)| sf)
            .collect();
        let a_mcps: Vec<&McpServerInfo> = mcp_summary
            .iter()
            .filter(|m| (mcp_masks_by_file.get(m.file.as_str()).copied().unwrap_or(0) & bit) != 0)
            .collect();

        if a_instr.is_empty() && a_skills.is_empty() && a_mcps.is_empty() {
            continue;
        }

        let i_tok: usize = a_instr.iter().map(|f| f.est_tokens).sum();
        let s_tok: usize = a_skills
            .iter()
            .map(|f| {
                *skill_meta_tokens_by_path
                    .get(f.path.as_str())
                    .unwrap_or(&80)
            })
            .sum();
        let m_tok: usize = a_mcps.iter().map(|m| m.est_tokens).sum();
        per_agent.insert(
            agent.as_str().to_string(),
            Summary {
                instruction_files: a_instr.len(),
                skill_files: a_skills.len(),
                mcp_servers: a_mcps.len(),
                est_instruction_tokens: i_tok,
                est_skill_metadata_tokens: s_tok,
                est_mcp_schema_tokens: m_tok,
                est_total_startup_tokens: i_tok + s_tok + m_tok,
            },
        );
    }

    let mut disabled_by_file: HashMap<&str, HashSet<String>> = HashMap::new();
    for cf in &filtered_refs {
        if cf.kind == "instructions" || cf.kind == "skill" {
            let disabled = extract_disabled_rules(&cf.content);
            if !disabled.is_empty() {
                for alias in &cf.aliases {
                    disabled_by_file.insert(alias.as_str(), disabled.clone());
                }
                disabled_by_file.insert(cf.path.as_str(), disabled);
            }
        }
    }

    let known_paths: HashSet<&str> = filtered_refs.iter().map(|f| f.path.as_str()).collect();
    findings.retain(|f| {
        if opts
            .ignore_rules
            .iter()
            .any(|r| r.eq_ignore_ascii_case(&f.code))
        {
            return false;
        }
        let code_upper = f.code.to_uppercase();
        let inline_disabled = f.files.iter().any(|file_ref| {
            let (path, _) = split_file_ref(file_ref, &known_paths);
            disabled_by_file
                .get(path)
                .map(|set| set.contains("ALL") || set.contains(&code_upper))
                .unwrap_or(false)
        });
        !inline_disabled
    });

    let instruction_file_count = instr_files.len();
    let skill_file_count = skill_files.len();
    let project_root = files.iter().find_map(|f| f.project_root.clone());
    let report_files: Vec<ContextFile> = filtered_refs.into_iter().cloned().collect();

    LintReport {
        files: report_files,
        mcp_servers: mcp_summary,
        summary: Summary {
            instruction_files: instruction_file_count,
            skill_files: skill_file_count,
            mcp_servers: 0, // updated below
            est_instruction_tokens: total_instr_tokens,
            est_skill_metadata_tokens: total_skill_meta_tokens,
            est_mcp_schema_tokens: total_mcp_tokens,
            est_total_startup_tokens: total_instr_tokens
                + total_skill_meta_tokens
                + total_mcp_tokens,
        },
        per_agent,
        findings,
        project_root,
    }
    .with_mcp_count()
}

fn sarif_uri(path: &str, project_root: Option<&Path>) -> String {
    if let Some(root) = project_root {
        let p = Path::new(path);
        if let Ok(rel) = p.strip_prefix(root) {
            return rel.to_string_lossy().replace('\\', "/");
        }
        if let (Ok(canon_p), Ok(canon_root)) = (fs::canonicalize(p), fs::canonicalize(root)) {
            if let Ok(rel) = canon_p.strip_prefix(&canon_root) {
                return rel.to_string_lossy().replace('\\', "/");
            }
        }
    } else if path.ends_with("/.contextlint.toml") || path.ends_with("\\.contextlint.toml") {
        return ".contextlint.toml".to_string();
    }
    path.replace('\\', "/")
}

impl LintReport {
    fn with_mcp_count(mut self) -> Self {
        self.summary.mcp_servers = self.mcp_servers.len();
        self
    }

    pub fn to_sarif(&self) -> serde_json::Value {
        let project_root = self
            .project_root
            .as_deref()
            .or_else(|| self.files.iter().find_map(|f| f.project_root.as_deref()));
        let known_paths: HashSet<&str> = self.files.iter().map(|f| f.path.as_str()).collect();
        let mut seen_rules: BTreeMap<&str, ()> = BTreeMap::new();
        for f in &self.findings {
            seen_rules.insert(f.code.as_str(), ());
        }
        let rules: Vec<serde_json::Value> = seen_rules
            .keys()
            .map(|id| {
                serde_json::json!({
                    "id": id,
                    "shortDescription": { "text": id }
                })
            })
            .collect();

        let results: Vec<serde_json::Value> = self
            .findings
            .iter()
            .map(|f| {
                let level = match f.severity.as_str() {
                    "error" => "error",
                    "warning" => "warning",
                    _ => "note",
                };
                let locations: Vec<serde_json::Value> = f
                    .files
                    .iter()
                    .map(|file_ref| {
                        let (path, line) = split_file_ref(file_ref, &known_paths);
                        let uri = sarif_uri(path, project_root);
                        let mut phys = serde_json::json!({
                            "artifactLocation": { "uri": uri }
                        });
                        if let Some(ln) = line {
                            phys["region"] = serde_json::json!({ "startLine": ln });
                        }
                        serde_json::json!({ "physicalLocation": phys })
                    })
                    .collect();

                serde_json::json!({
                    "ruleId": f.code,
                    "level": level,
                    "message": { "text": f.message },
                    "locations": locations
                })
            })
            .collect();

        serde_json::json!({
            "$schema": "https://raw.githubusercontent.com/oasis-tcs/sarif-spec/master/Schemata/sarif-schema-2.1.0.json",
            "version": "2.1.0",
            "runs": [
                {
                    "tool": {
                        "driver": {
                            "name": "context-lint",
                            "version": env!("CARGO_PKG_VERSION"),
                            "informationUri": "https://github.com/alexisrazok/context-lint",
                            "rules": rules
                        }
                    },
                    "results": results
                }
            ]
        })
    }
}

#[cfg(test)]
mod unit_tests {
    use super::*;

    #[test]
    fn neg_re_classifies_must_not_and_spanish_prohibitions_as_negative() {
        for line in [
            "- You must not commit secrets",
            "- You should not commit secrets",
            "- You shouldn't commit secrets",
            "- You cannot commit secrets",
            "- You can't commit secrets",
            "- No hagas commit de secretos",
            "- No ejecutes comandos destructivos",
            "- No pongas claves en el repo",
            "- No guardes tokens en texto plano",
            "- No subas credenciales a git",
        ] {
            let dirs = extract_directives(line, "CLAUDE.md");
            assert_eq!(dirs.len(), 1, "expected 1 directive for: {}", line);
            assert_eq!(dirs[0].polarity, '-', "expected '-' polarity for: {}", line);
        }
    }

    #[test]
    fn extract_disabled_rules_skips_yaml_frontmatter() {
        let content = "---\nname: demo\nnote: <!-- context-lint-disable ALL -->\n---\n# Body\n<!-- context-lint-disable DUP_RULE -->\n";
        let disabled = extract_disabled_rules(content);
        assert!(!disabled.contains("ALL"));
        assert!(disabled.contains("DUP_RULE"));
    }

    #[test]
    fn parse_skill_frontmatter_handles_leading_bom() {
        let content = "\u{feff}---\nname: bom-skill\ndescription: Works with BOM\n---\n# Body\n";
        let meta = parse_skill_frontmatter(content);
        assert!(meta.has_frontmatter);
        assert_eq!(meta.name.as_deref(), Some("bom-skill"));
        assert_eq!(meta.description.as_deref(), Some("Works with BOM"));
    }

    #[test]
    fn sarif_uri_relativizes_contextlint_toml_without_project_root() {
        assert_eq!(
            sarif_uri("/tmp/some-project/.contextlint.toml", None),
            ".contextlint.toml"
        );
    }

    #[test]
    fn extract_directives_skips_yaml_frontmatter_with_leading_bom() {
        let content = "\u{feff}---\ndescription: Always use yarn\n---\n- Always use npm\n";
        let dirs = extract_directives(content, ".cursor/rules/test.mdc");
        assert_eq!(dirs.len(), 1);
        assert!(dirs[0].normalized.contains("npm"));
        assert!(!dirs[0].normalized.contains("yarn"));
    }
}
