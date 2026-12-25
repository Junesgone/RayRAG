//! Rust equivalent of RAGFlow `rag/llm/tool_decorator.py`.
//!
//! A Rust function cannot be reflected on at runtime the way Python's
//! `inspect.signature` + `typing.get_type_hints` can, so the port keeps the
//! same contract with an explicit signature descriptor (`ToolParam` derived
//! from Rust type annotations) and the same docstring parser (reST `:param:`
//! and Google `Args:` sections).  `FunctionTool` is the `@tool`-decorated
//! callable: it carries the generated OpenAI schema and an async handler, and
//! `FunctionToolSession` is the matching `ToolCallSession` adapter with
//! per-tool timeout overrides.

use anyhow::{Result, anyhow, bail};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

/// JSON-schema scalar/container type for one tool parameter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JsonType {
    String,
    Integer,
    Number,
    Boolean,
    Array,
    Object,
    Null,
}

impl JsonType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::String => "string",
            Self::Integer => "integer",
            Self::Number => "number",
            Self::Boolean => "boolean",
            Self::Array => "array",
            Self::Object => "object",
            Self::Null => "null",
        }
    }

    /// Best-effort mapping from a Rust/Python annotation string, mirroring
    /// `_py_type_to_json`: unknown types fall back to `string` so the schema
    /// stays valid when annotations are missing.
    pub fn from_annotation(annotation: &str) -> Self {
        let trimmed = annotation.trim();
        if trimmed.is_empty() {
            return Self::String;
        }
        // `Optional[T]`, `Option<T>` and `T | None` unwrap the non-None branch.
        if let Some(inner) = trimmed
            .strip_prefix("Optional[")
            .or_else(|| trimmed.strip_prefix("Option<"))
        {
            let inner = inner
                .trim_end_matches(']')
                .trim_end_matches('>')
                .trim();
            return Self::from_annotation(inner);
        }
        if let Some((left, _)) = trimmed.split_once(" | ") {
            let left = left.trim();
            if left != "None" && left != "()" {
                return Self::from_annotation(left);
            }
        }
        let lower = trimmed.to_ascii_lowercase();
        let leaf = lower.rsplit('/').next().unwrap_or(&lower);
        if matches!(
            leaf,
            "str" | "string" | "&str" | "&'static str" | "text" | "char"
        ) || leaf.starts_with("string")
        {
            return Self::String;
        }
        if matches!(
            leaf,
            "int" | "i8" | "i16" | "i32" | "i64" | "i128" | "isize" | "u8"
                | "u16" | "u32" | "u64" | "u128" | "usize" | "integer"
        ) {
            return Self::Integer;
        }
        if matches!(leaf, "float" | "f32" | "f64" | "number" | "decimal") {
            return Self::Number;
        }
        if matches!(leaf, "bool" | "boolean") {
            return Self::Boolean;
        }
        if leaf == "none" || leaf == "null" {
            return Self::Null;
        }
        if lower.starts_with("vec<")
            || lower.starts_with("list[")
            || lower.starts_with("sequence[")
            || lower.starts_with("set[")
            || lower.starts_with("tuple[")
            || lower.starts_with("frozenset[")
            || lower == "list"
            || lower == "set"
        {
            return Self::Array;
        }
        if lower.starts_with("hashmap<")
            || lower.starts_with("btreemap<")
            || lower.starts_with("map<")
            || lower.starts_with("dict[")
            || lower == "dict"
            || lower == "object"
        {
            return Self::Object;
        }
        Self::String
    }
}

/// One parameter of a function tool.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolParam {
    pub name: String,
    pub ty: JsonType,
    pub description: Option<String>,
    pub required: bool,
    /// Element schema for [`JsonType::Array`] parameters.
    pub items: Option<JsonType>,
}

impl ToolParam {
    pub fn required(name: impl Into<String>, ty: JsonType) -> Self {
        Self {
            name: name.into(),
            ty,
            description: None,
            required: true,
            items: None,
        }
    }

    pub fn optional(name: impl Into<String>, ty: JsonType) -> Self {
        Self::required(name, ty).with_optional(true)
    }

    /// Derive the JSON type from a Rust type annotation (e.g. `"Option<i64>"`).
    pub fn from_annotation(name: impl Into<String>, annotation: &str) -> Self {
        Self::required(name, JsonType::from_annotation(annotation))
    }

    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }

    pub fn with_optional(mut self, optional: bool) -> Self {
        self.required = !optional;
        self
    }

    pub fn with_item_type(mut self, items: JsonType) -> Self {
        self.items = Some(items);
        self
    }

    pub fn schema(&self) -> Value {
        let mut schema = Map::new();
        schema.insert("type".into(), Value::String(self.ty.as_str().into()));
        if let Some(items) = self.items {
            schema.insert("items".into(), json!({"type": items.as_str()}));
        } else if self.ty == JsonType::Array {
            schema.insert("items".into(), json!({"type": "string"}));
        }
        if let Some(description) = &self.description {
            schema.insert("description".into(), Value::String(description.clone()));
        }
        Value::Object(schema)
    }
}

/// Dedent a docstring like `inspect.cleandoc`: trim leading/trailing blank
/// lines and remove the common leading whitespace.
pub(crate) fn cleandoc(docstring: &str) -> Vec<String> {
    let lines: Vec<&str> = docstring.lines().collect();
    let mut start = 0;
    let mut end = lines.len();
    while start < end && lines[start].trim().is_empty() {
        start += 1;
    }
    while end > start && lines[end - 1].trim().is_empty() {
        end -= 1;
    }
    if start >= end {
        return Vec::new();
    }
    // `inspect.cleandoc` ignores the first line's indentation.
    let mut margin = usize::MAX;
    for (index, line) in lines[start..end].iter().enumerate() {
        if index == 0 {
            continue;
        }
        let stripped = line.trim_start();
        if stripped.is_empty() {
            continue;
        }
        let indent = line.len() - stripped.len();
        margin = margin.min(indent);
    }
    if margin == usize::MAX {
        margin = 0;
    }
    lines[start..end]
        .iter()
        .enumerate()
        .map(|(index, line)| {
            let text = if index == 0 { line.trim() } else { line.trim_start() };
            if text.is_empty() {
                String::new()
            } else if index == 0 {
                text.to_string()
            } else {
                let cut = line.len().min(margin);
                line[cut..].to_string()
            }
        })
        .collect()
}

/// Pull the function description and per-parameter docs out of a docstring.
///
/// Recognises reST/Sphinx (`:param name: description`) and Google (`Args:`
/// sections) with multi-line continuations, mirroring `_parse_param_docs`.
pub fn parse_param_docs(docstring: &str) -> (String, HashMap<String, String>) {
    let lines = cleandoc(docstring);
    let mut desc_lines: Vec<String> = Vec::new();
    let mut param_docs: HashMap<String, String> = HashMap::new();
    let mut state = "desc";
    let mut current_param: Option<String> = None;
    let mut current_indent = 0usize;
    let mut after_first_param = false;
    let google_args_headers = ["Args:", "Arguments:", "Parameters:"];
    let google_section_headers = [
        "Returns:",
        "Return:",
        "Yields:",
        "Yield:",
        "Raises:",
        "Notes:",
        "Note:",
        "Examples:",
        "Example:",
        "Attributes:",
        "Attribute:",
        "Todo:",
        "See Also:",
        "Warning:",
        "Warnings:",
        "Tip:",
    ];

    for line in lines {
        let stripped = line.trim();
        let line_indent = line.len() - line.trim_start().len();

        // reST `:param name: desc` works in any state and resets it.
        if let Some(rest) = stripped.strip_prefix(":param") {
            let rest = rest.trim_start();
            if let Some((name, desc)) = rest.split_once(':') {
                let name = name.trim();
                if !name.is_empty()
                    && name.chars().all(|ch| ch.is_alphanumeric() || ch == '_')
                {
                    param_docs.insert(name.to_string(), desc.trim().to_string());
                    current_param = Some(name.to_string());
                    current_indent = line_indent;
                    state = "rst_param";
                    after_first_param = true;
                    continue;
                }
            }
        }

        if google_args_headers.contains(&stripped) {
            state = "google_args";
            current_param = None;
            after_first_param = true;
            continue;
        }
        if google_section_headers.contains(&stripped) {
            state = "other_section";
            current_param = None;
            after_first_param = true;
            continue;
        }

        if state == "google_args" && line_indent > 0 {
            // `name (type): desc`
            if let Some((head, desc)) = stripped.split_once(':') {
                let name = head
                    .split('(')
                    .next()
                    .unwrap_or(head)
                    .trim();
                if !name.is_empty()
                    && name.chars().all(|ch| ch.is_alphanumeric() || ch == '_')
                {
                    param_docs.insert(name.to_string(), desc.trim().to_string());
                    current_param = Some(name.to_string());
                    current_indent = line_indent;
                    continue;
                }
            }
        }

        if matches!(state, "rst_param" | "google_args")
            && current_param.is_some()
            && !stripped.is_empty()
            && line_indent > current_indent
        {
            let name = current_param.clone().unwrap();
            let entry = param_docs.entry(name).or_default();
            if !entry.is_empty() {
                entry.push(' ');
            }
            entry.push_str(stripped);
            continue;
        }

        if stripped.is_empty() {
            current_param = None;
            continue;
        }

        if !after_first_param {
            desc_lines.push(line);
        }
    }

    (desc_lines.join("\n").trim().to_string(), param_docs)
}

/// Build the OpenAI function schema (`type: function`, `function: ...`).
pub fn build_openai_schema(
    name: &str,
    description: &str,
    params: &[ToolParam],
    docstring: Option<&str>,
) -> Value {
    let (doc_description, param_docs) = docstring
        .map(parse_param_docs)
        .unwrap_or_else(|| (String::new(), HashMap::new()));
    let mut properties = Map::new();
    let mut required: Vec<Value> = Vec::new();
    for param in params {
        if matches!(param.name.as_str(), "self" | "cls") {
            continue;
        }
        let mut schema = param.schema();
        if let Some(description) = param_docs
            .get(&param.name)
            .filter(|value| !value.is_empty())
            .or(param.description.as_ref())
        {
            if let Some(object) = schema.as_object_mut() {
                object.insert("description".into(), Value::String(description.clone()));
            }
        }
        properties.insert(param.name.clone(), schema);
        if param.required {
            required.push(Value::String(param.name.clone()));
        }
    }
    let description = if !description.trim().is_empty() {
        description.trim().to_string()
    } else if !doc_description.is_empty() {
        doc_description
    } else {
        name.to_string()
    };
    json!({
        "type": "function",
        "function": {
            "name": name,
            "description": description,
            "parameters": {
                "type": "object",
                "properties": properties,
                "required": required,
            }
        }
    })
}

/// Future returned by a tool handler.
pub type ToolFuture = Pin<Box<dyn Future<Output = Result<Value>> + Send>>;
/// Argument map handed to a tool handler (a JSON object).
pub type ToolArgs = Map<String, Value>;
/// Async tool handler.
pub type ToolHandler = Arc<dyn Fn(ToolArgs) -> ToolFuture + Send + Sync>;

/// The Rust equivalent of a `@tool`-decorated Python callable.
#[derive(Clone)]
pub struct FunctionTool {
    schema: Value,
    handler: ToolHandler,
    /// `None` = `@tool` (fall back to the session timeout);
    /// `Some(None)` = `@tool(timeout=None)` (wait forever);
    /// `Some(Some(d))` = per-tool timeout.
    timeout: Option<Option<Duration>>,
}

impl std::fmt::Debug for FunctionTool {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("FunctionTool")
            .field("name", &self.name())
            .field("timeout", &self.timeout)
            .finish()
    }
}

impl FunctionTool {
    /// Describe and register one function.  `description` is used when the
    /// docstring has no free-text summary, mirroring `_build_openai_schema`'s
    /// fallback to the function name.
    pub fn new(
        name: impl Into<String>,
        description: impl Into<String>,
        params: Vec<ToolParam>,
        handler: ToolHandler,
    ) -> Self {
        let name = name.into();
        let schema = build_openai_schema(&name, &description.into(), &params, None);
        Self {
            schema,
            handler,
            timeout: None,
        }
    }

    /// Like [`FunctionTool::new`] but pulls the description and per-parameter
    /// docs from a docstring (reST or Google style).
    pub fn with_docstring(
        name: impl Into<String>,
        docstring: &str,
        params: Vec<ToolParam>,
        handler: ToolHandler,
    ) -> Self {
        let name = name.into();
        let schema = build_openai_schema(&name, "", &params, Some(docstring));
        Self {
            schema,
            handler,
            timeout: None,
        }
    }

    /// Wrap a synchronous handler; it runs inside a blocking task so a slow
    /// tool never stalls the async runtime (mirrors `thread_pool_exec`).
    pub fn new_sync<F>(
        name: impl Into<String>,
        description: impl Into<String>,
        params: Vec<ToolParam>,
        handler: F,
    ) -> Self
    where
        F: Fn(ToolArgs) -> Result<Value> + Send + Sync + 'static,
    {
        let handler = Arc::new(handler);
        let boxed: ToolHandler = Arc::new(move |args| {
            let handler = Arc::clone(&handler);
            Box::pin(async move {
                tokio::task::spawn_blocking(move || handler(args))
                    .await
                    .map_err(|error| anyhow!("Tool thread panicked: {error}"))?
            })
        });
        Self::new(name, description, params, boxed)
    }

    /// Like [`FunctionTool::new_sync`] with a docstring.
    pub fn new_sync_with_docstring<F>(
        name: impl Into<String>,
        docstring: &str,
        params: Vec<ToolParam>,
        handler: F,
    ) -> Self
    where
        F: Fn(ToolArgs) -> Result<Value> + Send + Sync + 'static,
    {
        let handler = Arc::new(handler);
        let boxed: ToolHandler = Arc::new(move |args| {
            let handler = Arc::clone(&handler);
            Box::pin(async move {
                tokio::task::spawn_blocking(move || handler(args))
                    .await
                    .map_err(|error| anyhow!("Tool thread panicked: {error}"))?
            })
        });
        Self::with_docstring(name, docstring, params, boxed)
    }

    /// Wrap an async handler.
    pub fn new_async<F, Fut>(
        name: impl Into<String>,
        description: impl Into<String>,
        params: Vec<ToolParam>,
        handler: F,
    ) -> Self
    where
        F: Fn(ToolArgs) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Value>> + Send + 'static,
    {
        let boxed: ToolHandler = Arc::new(move |args| Box::pin(handler(args)));
        Self::new(name, description, params, boxed)
    }

    /// `@tool(timeout=seconds)`
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(Some(timeout));
        self
    }

    /// `@tool(timeout=None)` — wait forever regardless of the session timeout.
    pub fn without_timeout(mut self) -> Self {
        self.timeout = Some(None);
        self
    }

    pub fn is_tool(&self) -> bool {
        true
    }

    pub fn openai_schema(&self) -> &Value {
        &self.schema
    }

    pub fn name(&self) -> &str {
        self.schema
            .pointer("/function/name")
            .and_then(Value::as_str)
            .unwrap_or_default()
    }

    pub fn timeout(&self) -> Option<Option<Duration>> {
        self.timeout
    }

    pub fn handler(&self) -> &ToolHandler {
        &self.handler
    }
}

/// The Rust equivalent of Python's `is_tool`: a `FunctionTool` is always a
/// decorated tool; any other callable passed to [`FunctionToolSession`] is not
/// representable in the typed API.
pub fn is_tool(tool: &FunctionTool) -> bool {
    tool.is_tool()
}

/// Adapter that executes [`FunctionTool`]s by name, mirroring
/// `tool_decorator.FunctionToolSession`.
#[derive(Clone, Default)]
pub struct FunctionToolSession {
    /// Registration order is preserved so `schemas()` matches Python's dict
    /// insertion order.
    order: Vec<String>,
    tools: HashMap<String, FunctionTool>,
}

impl FunctionToolSession {
    /// Build a session from decorated tools.  A duplicate name overwrites the
    /// earlier tool in place, matching Python's `tools_map[name] = fn`.
    pub fn new(tools: Vec<FunctionTool>) -> Self {
        let mut session = Self::default();
        for tool in tools {
            let name = tool.name().to_string();
            if !session.tools.contains_key(&name) {
                session.order.push(name.clone());
            }
            session.tools.insert(name, tool);
        }
        session
    }

    /// Try to register a tool, rejecting an empty function name.
    pub fn register(&mut self, tool: FunctionTool) -> Result<()> {
        let name = tool.name().trim().to_string();
        if name.is_empty() {
            bail!("tool schema is missing function.name");
        }
        if !self.tools.contains_key(&name) {
            self.order.push(name.clone());
        }
        self.tools.insert(name, tool);
        Ok(())
    }

    /// OpenAI-format function schemas in registration order (`bind_tools`
    /// consumes these directly).
    pub fn schemas(&self) -> Vec<Value> {
        self.order
            .iter()
            .filter_map(|name| self.tools.get(name))
            .map(|tool| tool.openai_schema().clone())
            .collect()
    }

    pub fn tool_names(&self) -> Vec<&str> {
        self.order.iter().map(String::as_str).collect()
    }

    pub fn contains(&self, name: &str) -> bool {
        self.tools.contains_key(name)
    }

    /// Inspect a registered tool's schema.
    pub fn schema(&self, name: &str) -> Option<&Value> {
        self.tools.get(name).map(FunctionTool::openai_schema)
    }

    /// Execute a tool synchronously.  Must be called outside a Tokio runtime
    /// (the caller is expected to own its own runtime boundary, like
    /// Python's `asyncio.run`).
    pub fn tool_call(
        &self,
        name: &str,
        arguments: Value,
        request_timeout: Duration,
    ) -> Result<Value> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| anyhow!("failed to build tool runtime: {error}"))?;
        runtime.block_on(self.tool_call_async(name, arguments, request_timeout))
    }

    /// Execute a tool asynchronously, enforcing the per-tool timeout override
    /// (`@tool(timeout=N)`) over the caller's `request_timeout`.
    pub async fn tool_call_async(
        &self,
        name: &str,
        arguments: Value,
        request_timeout: Duration,
    ) -> Result<Value> {
        let Some(tool) = self.tools.get(name) else {
            bail!("Tool '{name}' is not registered");
        };
        let Value::Object(arguments) = arguments else {
            bail!(
                "Tool arguments for {name} must be an object, got {}",
                json_type_name(&arguments)
            );
        };
        tracing::info!(
            target: "function_tool",
            "[Function tool] Running the {} tool with: {}",
            name,
            format!("{arguments:?}").chars().take(200).collect::<String>()
        );
        let future = (tool.handler())(arguments);
        let effective = match tool.timeout() {
            Some(configured) => configured,
            None => Some(request_timeout),
        };
        match effective {
            Some(timeout) => match tokio::time::timeout(timeout, future).await {
                Ok(result) => result,
                Err(_) => bail!("Tool '{name}' timed out after {:?}", timeout),
            },
            None => future.await,
        }
    }
}

fn json_type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}


