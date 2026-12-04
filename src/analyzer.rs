use regex::Regex;
use serde::Serialize;
use std::collections::{HashMap, HashSet};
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

#[derive(Debug, Clone, Serialize)]
pub struct LintReport {
    pub files: Vec<ContextFile>,
    pub mcp_servers: Vec<McpServerInfo>,
    pub summary: Summary,
    pub findings: Vec<Finding>,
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
            r"(?i)\b(never|do not|don't|avoid|forbid|prohibit|nunca|no uses|no utilices|evita|prohibido)\b",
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
    let chars: Vec<char> = input.chars().collect();
    let mut no_comments = String::with_capacity(input.len());
    let mut i = 0;
    let mut in_string = false;
    let mut escape = false;

    while i < chars.len() {
        let ch = chars[i];
        if in_string {
            no_comments.push(ch);
            if escape {
                escape = false;
            } else if ch == '\\' {
                escape = true;
            } else if ch == '"' {
                in_string = false;
            }
            i += 1;
            continue;
        }

        if ch == '"' {
            in_string = true;
            no_comments.push(ch);
            i += 1;
            continue;
        }

        if ch == '/' && i + 1 < chars.len() {
            if chars[i + 1] == '/' {
                i += 2;
                while i < chars.len() && chars[i] != '\n' {
                    i += 1;
                }
                continue;
            }
            if chars[i + 1] == '*' {
                i += 2;
                while i + 1 < chars.len() && !(chars[i] == '*' && chars[i + 1] == '/') {
                    i += 1;
                }
                i = (i + 2).min(chars.len());
                continue;
            }
        }

        no_comments.push(ch);
        i += 1;
    }

    let nc_chars: Vec<char> = no_comments.chars().collect();
    let mut out = String::with_capacity(no_comments.len());
    let mut j = 0;
    in_string = false;
    escape = false;

    while j < nc_chars.len() {
        let ch = nc_chars[j];
        if in_string {
            out.push(ch);
            if escape {
                escape = false;
            } else if ch == '\\' {
                escape = true;
            } else if ch == '"' {
                in_string = false;
            }
            j += 1;
            continue;
        }

        if ch == '"' {
            in_string = true;
            out.push(ch);
            j += 1;
            continue;
        }

        if ch == ',' {
            let mut k = j + 1;
            while k < nc_chars.len() && nc_chars[k].is_whitespace() {
                k += 1;
            }
            if k < nc_chars.len() && (nc_chars[k] == '}' || nc_chars[k] == ']') {
                j += 1;
                continue;
            }
        }

        out.push(ch);
        j += 1;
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
        let val = toml::from_str::<toml::Value>(&cf.content)
            .map_err(|e| format!("Invalid TOML in {}: {}", cf.file_name, e))?;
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
    let val = serde_json::from_str::<serde_json::Value>(&cleaned)
        .map_err(|e| format!("Invalid JSON/JSONC in {}: {}", cf.file_name, e))?;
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
                ("comments", r"\b(comment|comments|comentario|comentarios|docstring|docstrings)\b"),
                ("commits", r"\b(commit|commits)\b"),
                ("docs", r"\b(docs|documentation|documentación|readme)\b"),
                ("identifiers", r"\b(identifier|identifiers|variable|variables|naming)\b"),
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

pub fn analyze_context(
    files: &[ContextFile],
    max_tokens_warn: usize,
    max_tokens_err: usize,
) -> LintReport {
    let mut findings = Vec::new();
    let mut directives = Vec::new();
    let mut mcp_summary = Vec::new();

    let instr_files: Vec<&ContextFile> =
        files.iter().filter(|f| f.kind == "instructions").collect();
    let skill_files: Vec<&ContextFile> = files.iter().filter(|f| f.kind == "skill").collect();
    let mcp_files: Vec<&ContextFile> = files.iter().filter(|f| f.kind == "mcp").collect();

    for cf in files.iter().filter(|f| f.kind == "broken_symlink") {
        findings.push(Finding {
            severity: "warning".into(),
            code: "BROKEN_SYMLINK".into(),
            message: format!("Broken symlink: {} (target does not exist).", cf.path),
            files: vec![cf.path.clone()],
        });
    }

    for cf in &instr_files {
        if cf.est_tokens >= max_tokens_err {
            findings.push(Finding {
                severity: "error".into(),
                code: "BLOAT_ERR".into(),
                message: format!(
                    "{} ({}) is very large ({} est. tokens, {} lines). Split or move details to skills.",
                    cf.file_name, cf.scope, cf.est_tokens, cf.lines
                ),
                files: vec![cf.path.clone()],
            });
        } else if cf.est_tokens >= max_tokens_warn {
            findings.push(Finding {
                severity: "warning".into(),
                code: "BLOAT_WARN".into(),
                message: format!(
                    "{} ({}) exceeds recommended {} tokens ({} est. tokens, {} lines).",
                    cf.file_name, cf.scope, max_tokens_warn, cf.est_tokens, cf.lines
                ),
                files: vec![cf.path.clone()],
            });
        }
        directives.extend(extract_directives(&cf.content, &cf.path));
    }

    let proj_claude = instr_files
        .iter()
        .find(|f| f.scope == "project" && f.file_name == "CLAUDE.md");
    let proj_agents = instr_files
        .iter()
        .find(|f| f.scope == "project" && f.file_name == "AGENTS.md");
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
            r"^(?:(?:always|never|do not|don t|use|prefer|must|require|avoid|forbid|prohibit|siempre|nunca|usa|utiliza|prefiere|debes|no uses|no utilices|evita|prohibido)\s+)+",
        )
        .unwrap()
    });
    let mut seen_norm: HashMap<String, Directive> = HashMap::new();
    for d in &directives {
        let core = cue_prefix_re.replace(&d.normalized, "").to_string();
        if core.chars().count() < 12 {
            continue;
        }
        if let Some(prev) = seen_norm.get(&core) {
            if prev.polarity == d.polarity {
                if prev.source != d.source {
                    findings.push(Finding {
                        severity: "info".into(),
                        code: "DUP_RULE".into(),
                        message: format!(
                            "Duplicate rule in two files: \"{}\"",
                            d.raw.chars().take(70).collect::<String>()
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
                        prev.raw.chars().take(55).collect::<String>(),
                        d.raw.chars().take(55).collect::<String>()
                    ),
                    files: vec![
                        format!("{}:{}", prev.source, prev.line_no),
                        format!("{}:{}", d.source, d.line_no),
                    ],
                });
            }
        } else {
            seen_norm.insert(core, d.clone());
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

    for group in exclusive_groups {
        let mut matched: HashMap<&str, Vec<(&Directive, HashSet<&'static str>)>> = HashMap::new();
        for d in directives.iter().filter(|d| d.polarity == '+') {
            let text_for_group;
            let target_text = if group.name == "package_manager" {
                text_for_group = npm_non_manager_re
                    .replace_all(&d.normalized, "")
                    .into_owned();
                text_for_group.as_str()
            } else {
                d.normalized.as_str()
            };

            let scopes = directive_scopes(group.name, &d.normalized);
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
        for (srv, srv_scope) in parsed.servers {
            if disabled_servers.contains(&srv) {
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
    let total_skill_meta_tokens = skill_files.len() * 80;

    LintReport {
        files: files.to_vec(),
        mcp_servers: mcp_summary,
        summary: Summary {
            instruction_files: instr_files.len(),
            skill_files: skill_files.len(),
            mcp_servers: 0, // updated below
            est_instruction_tokens: total_instr_tokens,
            est_skill_metadata_tokens: total_skill_meta_tokens,
            est_mcp_schema_tokens: total_mcp_tokens,
            est_total_startup_tokens: total_instr_tokens
                + total_skill_meta_tokens
                + total_mcp_tokens,
        },
        findings,
    }
    .with_mcp_count()
}

impl LintReport {
    fn with_mcp_count(mut self) -> Self {
        self.summary.mcp_servers = self.mcp_servers.len();
        self
    }
}
