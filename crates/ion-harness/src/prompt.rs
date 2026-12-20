use std::{
    collections::HashSet,
    fmt::Write,
    io,
    path::{Path, PathBuf},
};

use ion_agent::ToolCatalog;

use crate::{
    instructions::{self, Instruction},
    search::posix,
    skills::{self, Skill, SkillOptions, escape, format_available_skills},
};

#[derive(Default)]
pub struct WorkspacePrompt {
    pub ion_home: Option<PathBuf>,
    pub user_home: Option<PathBuf>,
    pub no_instructions: bool,
    pub no_skills: bool,
    pub explicit_skills: Vec<PathBuf>,
    pub custom_prompt: Option<String>,
    pub append_prompt: Option<String>,
}

#[derive(Default)]
pub struct WorkspaceResources {
    pub skills: Vec<Skill>,
    pub warnings: Vec<String>,
}

impl WorkspacePrompt {
    fn skills(&self, cwd: &Path) -> skills::Discovery {
        if self.no_skills {
            skills::discover_in(cwd, &self.explicit_skills, [])
        } else {
            skills::discover(SkillOptions {
                cwd,
                ion_home: self.ion_home.as_deref(),
                user_home: self.user_home.as_deref(),
                explicit: &self.explicit_skills,
            })
        }
    }

    pub fn load(
        &self,
        cwd: &Path,
    ) -> io::Result<(impl Fn(&ToolCatalog) -> String + use<>, WorkspaceResources)> {
        let docs = if self.no_instructions {
            instructions::Discovery::default()
        } else {
            instructions::discover_with_warnings(cwd, None, self.ion_home.as_deref())?
        };
        let skills = self.skills(cwd);
        let render = prepare(SystemPromptOptions {
            cwd,
            active_tools: &[],
            custom_prompt: self.custom_prompt.as_deref(),
            append_prompt: self.append_prompt.as_deref(),
            instructions: &docs.docs,
            skills: &skills.skills,
        });
        Ok((
            move |tools: &ToolCatalog| {
                let names: Vec<_> = tools.specs().map(|tool| tool.name.as_str()).collect();
                render(&names)
            },
            WorkspaceResources {
                skills: skills.skills,
                warnings: docs.warnings.into_iter().chain(skills.warnings).collect(),
            },
        ))
    }
}

#[derive(Debug, Clone, Copy)]
pub struct SystemPromptOptions<'a> {
    pub cwd: &'a Path,
    pub active_tools: &'a [&'a str],
    pub custom_prompt: Option<&'a str>,
    pub append_prompt: Option<&'a str>,
    pub instructions: &'a [Instruction],
    pub skills: &'a [Skill],
}

impl<'a> SystemPromptOptions<'a> {
    pub fn new(cwd: &'a Path, active_tools: &'a [&'a str]) -> Self {
        Self {
            cwd,
            active_tools,
            custom_prompt: None,
            append_prompt: None,
            instructions: &[],
            skills: &[],
        }
    }
}

pub fn build_system_prompt(opts: SystemPromptOptions<'_>) -> String {
    prepare(opts)(opts.active_tools)
}

fn prepare(opts: SystemPromptOptions<'_>) -> impl Fn(&[&str]) -> String + use<> {
    let custom = opts.custom_prompt.map(str::to_owned);
    let mut context = Vec::new();
    if let Some(addendum) = opts.append_prompt.filter(|s| !s.is_empty()) {
        context.push(section("addendum", addendum));
    }
    if !opts.instructions.is_empty() {
        let docs: Vec<_> = opts
            .instructions
            .iter()
            .map(|doc| {
                let path = escape(&posix(&doc.path));
                format!(
                    "<project_instructions path=\"{path}\">\n{}\n</project_instructions>",
                    doc.text
                )
            })
            .collect();
        context.push(section("project_context", &docs.join("\n")));
    }
    let skills = format_available_skills(opts.skills);
    let cwd = opts
        .cwd
        .canonicalize()
        .or_else(|_| std::path::absolute(opts.cwd))
        .unwrap_or_else(|_| opts.cwd.to_path_buf());
    let cwd = format!("<cwd>{}</cwd>", escape(&posix(&cwd)));
    let environment = section(
        "environment",
        &format!("{cwd}\n<os>{}</os>", std::env::consts::OS),
    );

    move |active_tools: &[&str]| {
        let mut text = custom.clone().unwrap_or_else(|| preamble(active_tools));
        for part in &context {
            text.push_str("\n\n");
            text.push_str(part);
        }
        if !skills.is_empty()
            && let Some(reader) = ["read", "bash"]
                .into_iter()
                .find(|t| active_tools.contains(t))
        {
            let _ = write!(
                text,
                "\n\nUse {reader} to load the file at a skill's location when its description matches the task."
            );
            text.push_str(" Resolve its relative paths against the skill directory.\n\n");
            text.push_str(&skills);
        }
        text.push_str("\n\n");
        text.push_str(&environment);
        text
    }
}

fn preamble(active_tools: &[&str]) -> String {
    let mut parts = Vec::new();
    parts.push("You are an expert coding assistant operating inside Ion. Help users understand, change, and verify code.".into());
    let mut seen = HashSet::new();
    let tools: Vec<_> = active_tools
        .iter()
        .filter_map(|&name| {
            if seen.insert(name) {
                tool_snippet(name).map(|s| format!("- {name}: {s}"))
            } else {
                None
            }
        })
        .collect();
    if !tools.is_empty() {
        parts.push(section("tools", &tools.join("\n")));
    }
    let mut rules = vec![
        "Be concise.",
        "Show file paths clearly when referring to files.",
    ];
    let has = |name| active_tools.contains(&name);
    if has("bash") && !["grep", "find", "ls"].into_iter().any(has) {
        rules.push("Use bash for file operations like ls, rg, find");
    }
    for &name in active_tools {
        for &rule in tool_guidelines(name) {
            if !rules.contains(&rule) && (rule != READ_BEFORE_EDIT || has("read")) {
                rules.push(rule);
            }
        }
    }
    if has("codemode") && !has("bash") {
        rules.push("The bash tool is disabled. Python cannot spawn processes. Distinguish simulations from actual test runs.");
    }
    if has("codemode") && has("read") {
        rules.push(r#"In codemode, read workspace files with call_tool("read", {"path": "README.md"})["output"], not open()."#);
    }
    parts.push(section("rules", &format!("- {}", rules.join("\n- "))));
    parts.join("\n\n")
}

fn section(name: &str, body: &str) -> String {
    format!("<{name}>\n{body}\n</{name}>")
}

pub fn tool_snippet(name: &str) -> Option<&'static str> {
    Some(match name {
        "read" => "Read text files or attach supported images.",
        "web_search" => "Find public sources for current information.",
        "web_fetch" => "Read a public URL.",
        "write" => "Create a file or atomically replace its contents.",
        "edit" => "Replace unique text blocks in a file.",
        "bash" => "Run shell commands.",
        "grep" => "Search file contents.",
        "find" => "Find files by glob pattern.",
        "ls" => "List directory contents.",
        "codemode" => "Use Python to call tools, filter their output and return a compact result.",
        "compact" => "Compact older conversation context.",
        "mcp_search" => "Find and load MCP tools for the next request.",
        _ => return None,
    })
}

const READ_BEFORE_EDIT: &str = "Read a file before editing it.";

pub fn tool_guidelines(name: &str) -> &'static [&'static str] {
    match name {
        "read" => &["Use a read cursor to continue through truncated files."],
        "edit" => &[READ_BEFORE_EDIT, "Prefer edit over rewriting a whole file."],
        "write" => &["Use write for new files or complete replacements."],
        "bash" => &["Keep commands focused and quote paths that contain spaces."],
        "grep" => &["Narrow content searches with a path or glob when possible."],
        "find" => &["Use find to locate files by name or path pattern."],
        "ls" => &["Use ls to inspect a single directory."],
        "codemode" => &[
            "Prefer a direct tool call for a single operation. In codemode, print(list_tools()), api(name) and call_tool(name, args) work without imports.",
            "call_tool executes the real tool. Check ok, don't repeat successful calls, and return only what you need.",
        ],
        "compact" => &[
            "Call compact directly when older context can be summarized. Preserve the goal, constraints, decisions, and unfinished work.",
        ],
        "mcp_search" => &["Search for the capability needed, then call the loaded tool by name."],
        _ => &[],
    }
}
