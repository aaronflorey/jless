//! Model Context Protocol server (`jless --mcp`).
//!
//! Speaks newline-delimited JSON-RPC 2.0 over stdin/stdout so AI agents can
//! explore large JSON/YAML files without loading them into their context.
//! Nothing but protocol messages may be written to stdout.
//!
//! Tools live in `TOOLS`; each is a schema plus a `fn(&mut Server, &Json)`
//! handler returning the text to show the agent or an error message.

use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs;
use std::io::{self, BufRead, Write};
use std::ops::ControlFlow;
use std::path::PathBuf;
use std::time::SystemTime;

use serde_json::{json, Value as Json};

use crate::flatjson::{
    self, ContainerType, FlatJson, Index, OptionIndex, PathType, Value as FlatValue,
};
use crate::lineprinter::js_identifier;
use crate::options::DataFormat;
use crate::query;

const DEFAULT_PROTOCOL_VERSION: &str = "2025-06-18";
const MAX_LISTED_KEYS: usize = 30;
const DEFAULT_MAX_STRING: usize = 80;

const INSTRUCTIONS: &str = "Navigate large JSON/YAML files without reading them whole. \
Start with `outline` on the file to see its shape (keys, array lengths, sizes) and drill into \
interesting parts with `outline` and a `path`. Use `schema` on a large array to learn the fields \
and types of its records in one call, `search` to locate keys or values by text or regex, \
`get` to read exact values, and `query` to filter, count, group or reshape data with a jq filter. Every tool takes `file` (absolute, or relative to the server's \
working directory). Paths look like `.users[0].name`, `.config[\"my key\"]`, `.items[-1]`; `.` is \
the root. Paths printed by `search` can be passed straight to the other tools.";

const PATH_SYNTAX: &str = "Path syntax: `.` is the root; `.key`; `[\"key with spaces\"]` \
(JSON string literal); `[N]` array index; `[-N]` counts from the end (`[-1]` is the last item). \
Example: `.users[0].address[\"zip code\"]`. In files with several top-level values (NDJSON or \
concatenated JSON), `.` is the list of documents and `[i]` selects document i.";

// ---------------------------------------------------------------------------
// Tool table
// ---------------------------------------------------------------------------

type Handler = fn(&mut Server, &Json) -> Result<String, String>;

struct Tool {
    name: &'static str,
    description: &'static str,
    schema: fn() -> Json,
    handler: Handler,
}

const TOOLS: &[Tool] = &[
    Tool {
        name: "outline",
        description: "Show the structure of a JSON/YAML file or of the value at `path` as \
compact indented text, with container sizes and truncated string previews. Use it first to \
find where things are in a large file. Containers deeper than `depth` show only a summary \
like `[1203 items, 48 KB]`; containers with more than `limit` children are elided with a \
line saying how to page (`offset` skips children of the target container only). Paths in \
output lines are relative labels; combine them with their parents to build a `path`. \
Defaults: path=`.`, depth=2, limit=20, offset=0, max_string=80.",
        schema: outline_schema,
        handler: tool_outline,
    },
    Tool {
        name: "get",
        description: "Return exact values from a JSON/YAML file. Output is one `<path> = <json>` \
block per requested path (compact JSON on a single line; `pretty` indents it), using the \
canonical resolved path. Several `paths` can be fetched in one call; a bad path reports its \
error inline without failing the others. A value longer than `max_chars` (default 20000) is \
never cut mid-JSON: you get its summary instead, then use `outline`, a deeper path, or a larger \
max_chars. For multi-document files, `.` returns every document, one per line.",
        schema: get_schema,
        handler: tool_get,
    },
    Tool {
        name: "schema",
        description: "Infer the merged structure of the value at `path` in one pass, to \
understand a large array of records without reading them. All elements of an array are merged \
into one `[]` element shape, and objects are merged key by key in first-seen order. Each line is \
`key: types` with a first-seen example value (`e.g.`). `key?` with `(in N/M)` marks a key present \
in only N of M objects; several types are joined with `|`, most frequent first, followed by the \
count of each other type (`string|null (null 12×)`); arrays show `array[n]` or `array[min..max]` \
lengths. Objects with more than `max_keys` keys end with `… N more keys`; parts nested deeper \
than `max_depth` show only their type. A file with several top-level values is treated as an \
array of documents. Defaults: path=`.`, max_depth=6, max_keys=50.",
        schema: schema_schema,
        handler: tool_schema,
    },
    Tool {
        name: "search",
        description: "Find keys and/or values containing text and return their canonical \
paths, each with a preview of the matching value. Only primitive values (strings, numbers, \
booleans, null) are matched: strings by their unescaped content, others by their JSON text. A \
`(key)` suffix means the key matched (`(key, value)` if both did); lines without it matched \
by value. The first line gives the exact total, then one line per match, then a hint with the \
`offset` for the next page. `query` is a literal substring unless `regex` is true (Rust regex \
syntax). Matching ignores case unless `case_sensitive` is true. `match` limits the search to \
`keys`, `values` or `both`; `path` limits it to a subtree. Defaults: path=`.`, regex=false, \
case_sensitive=false, match=`both`, limit=50, offset=0, max_string=80.",
        schema: search_schema,
        handler: tool_search,
    },
    Tool {
        name: "query",
        description: "Run a jq filter on a JSON/YAML file, to select records by condition, \
aggregate, or reshape data without reading it. Example: \
`[.users[] | select(.age > 30)] | group_by(.city) | map({city: .[0].city, n: length})`. \
Returns one compact JSON value per line, as many as fit in `limit` and `max_chars`, then a hint \
with the `offset` for the next page. A single result longer than `max_chars` is never cut \
mid-JSON: you get its summary instead, so make the filter more specific. In files with several \
top-level values (NDJSON), the filter runs once per value, as in jq; use `[., inputs]` to get all \
of them as one array. Standard jq builtins are available except `env` and modules. Defaults: \
limit=50, offset=0, max_chars=20000.",
        schema: query_schema,
        handler: tool_query,
    },
];

fn with_file_property(mut properties: Json, required: &[&str]) -> Json {
    properties["file"] = json!({
        "type": "string",
        "description": "Path to a .json/.yaml/.yml file (absolute, or relative to the server's working directory). Files with other extensions are parsed as JSON."
    });
    let mut required_all = vec!["file"];
    required_all.extend_from_slice(required);
    json!({"type": "object", "properties": properties, "required": required_all})
}

fn outline_schema() -> Json {
    with_file_property(
        json!({
            "path": {"type": "string", "default": ".", "description": PATH_SYNTAX},
            "depth": {"type": "integer", "minimum": 0, "default": 2, "description": "How many levels below the target to expand."},
            "limit": {"type": "integer", "minimum": 0, "default": 20, "description": "Maximum children shown per container."},
            "offset": {"type": "integer", "minimum": 0, "default": 0, "description": "Children of the target container to skip (paging)."},
            "max_string": {"type": "integer", "minimum": 0, "default": DEFAULT_MAX_STRING, "description": "Strings longer than this many characters are truncated."}
        }),
        &[],
    )
}

fn get_schema() -> Json {
    with_file_property(
        json!({
            "paths": {"type": "array", "items": {"type": "string"}, "minItems": 1, "description": PATH_SYNTAX},
            "max_chars": {"type": "integer", "minimum": 0, "default": 20000, "description": "Per-value size limit; larger values return a summary."},
            "pretty": {"type": "boolean", "default": false, "description": "Indent the returned JSON."}
        }),
        &["paths"],
    )
}

fn schema_schema() -> Json {
    with_file_property(
        json!({
            "path": {"type": "string", "default": ".", "description": PATH_SYNTAX},
            "max_depth": {"type": "integer", "minimum": 0, "default": 6, "description": "Levels below the target to describe; deeper parts show only their type."},
            "max_keys": {"type": "integer", "minimum": 0, "default": 50, "description": "Keys shown per object; the rest are counted on an elision line."}
        }),
        &[],
    )
}

fn search_schema() -> Json {
    with_file_property(
        json!({
            "query": {"type": "string", "description": "Text to look for (a regular expression if `regex` is true)."},
            "path": {"type": "string", "default": ".", "description": PATH_SYNTAX},
            "regex": {"type": "boolean", "default": false, "description": "Treat `query` as a regular expression instead of a literal substring."},
            "case_sensitive": {"type": "boolean", "default": false, "description": "Match case exactly."},
            "match": {"type": "string", "enum": ["keys", "values", "both"], "default": "both", "description": "What to match against."},
            "limit": {"type": "integer", "minimum": 0, "default": 50, "description": "Maximum matches listed."},
            "offset": {"type": "integer", "minimum": 0, "default": 0, "description": "Matches to skip (paging)."},
            "max_string": {"type": "integer", "minimum": 0, "default": DEFAULT_MAX_STRING, "description": "Strings longer than this many characters are truncated in previews."}
        }),
        &["query"],
    )
}

fn query_schema() -> Json {
    with_file_property(
        json!({
            "filter": {"type": "string", "description": "The jq filter, e.g. `.items[] | select(.price > 10) | .name`."},
            "limit": {"type": "integer", "minimum": 0, "default": 50, "description": "Maximum results returned."},
            "offset": {"type": "integer", "minimum": 0, "default": 0, "description": "Results to skip (paging)."},
            "max_chars": {"type": "integer", "minimum": 0, "default": 20000, "description": "Size limit for all returned results together."}
        }),
        &["filter"],
    )
}

// ---------------------------------------------------------------------------
// Protocol loop
// ---------------------------------------------------------------------------

#[derive(Default)]
struct Server {
    cache: HashMap<PathBuf, Document>,
}

pub fn run(reader: impl BufRead, mut writer: impl Write) -> io::Result<()> {
    let mut server = Server::default();

    for line in reader.lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }

        let response = match serde_json::from_str::<Json>(&line) {
            Ok(message) => handle_message(&mut server, &message),
            Err(err) => Some(error_response(
                &Json::Null,
                -32700,
                &format!("Parse error: {err}"),
            )),
        };

        if let Some(response) = response {
            writeln!(writer, "{response}")?;
            writer.flush()?;
        }
    }

    Ok(())
}

fn error_response(id: &Json, code: i64, message: &str) -> Json {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

fn handle_message(server: &mut Server, message: &Json) -> Option<Json> {
    let Some(message) = message.as_object() else {
        return Some(error_response(
            &Json::Null,
            -32600,
            "Invalid request: expected a JSON object",
        ));
    };

    let id = message.get("id");
    let Some(method) = message.get("method").and_then(Json::as_str) else {
        // Responses to server requests (which we never send) carry no method.
        let is_response = message.contains_key("result") || message.contains_key("error");
        return match id {
            Some(id) if !is_response => Some(error_response(
                id,
                -32600,
                "Invalid request: missing method",
            )),
            _ => None,
        };
    };

    // Notifications have no id and never get a response.
    let id = id?;
    let params = message.get("params").unwrap_or(&Json::Null);

    let result = match method {
        "initialize" => Ok(initialize_result(params)),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(tools_list_result()),
        "tools/call" => tools_call_result(server, params),
        _ => Err((-32601, format!("Method not found: {method}"))),
    };

    Some(match result {
        Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
        Err((code, message)) => error_response(id, code, &message),
    })
}

fn initialize_result(params: &Json) -> Json {
    let protocol_version = params
        .get("protocolVersion")
        .and_then(Json::as_str)
        .unwrap_or(DEFAULT_PROTOCOL_VERSION);

    json!({
        "protocolVersion": protocol_version,
        "capabilities": {"tools": {}},
        "serverInfo": {"name": "jless", "version": env!("CARGO_PKG_VERSION")},
        "instructions": INSTRUCTIONS,
    })
}

fn tools_list_result() -> Json {
    let tools: Vec<Json> = TOOLS
        .iter()
        .map(|tool| {
            json!({
                "name": tool.name,
                "description": tool.description,
                "inputSchema": (tool.schema)(),
            })
        })
        .collect();
    json!({"tools": tools})
}

fn tools_call_result(server: &mut Server, params: &Json) -> Result<Json, (i64, String)> {
    let name = params
        .get("name")
        .and_then(Json::as_str)
        .ok_or((-32602, "Invalid params: missing tool name".to_string()))?;
    let tool = TOOLS
        .iter()
        .find(|tool| tool.name == name)
        .ok_or_else(|| (-32602, format!("Invalid params: unknown tool {name:?}")))?;

    let empty = json!({});
    let args = params.get("arguments").unwrap_or(&empty);
    if !args.is_object() {
        return Err((-32602, "Invalid params: arguments must be an object".into()));
    }

    let (text, is_error) = match (tool.handler)(server, args) {
        Ok(text) => (text, false),
        Err(message) => (message, true),
    };
    Ok(json!({"content": [{"type": "text", "text": text}], "isError": is_error}))
}

// ---------------------------------------------------------------------------
// Argument helpers
// ---------------------------------------------------------------------------

fn str_arg<'a>(args: &'a Json, name: &str) -> Result<&'a str, String> {
    args.get(name)
        .and_then(Json::as_str)
        .ok_or_else(|| format!("Argument `{name}` is required and must be a string"))
}

fn usize_arg(args: &Json, name: &str, default: usize) -> Result<usize, String> {
    match args.get(name) {
        None | Some(Json::Null) => Ok(default),
        Some(value) => value
            .as_u64()
            .map(|n| n as usize)
            .ok_or_else(|| format!("Argument `{name}` must be a non-negative integer")),
    }
}

fn path_arg(args: &Json) -> Result<&str, String> {
    match args.get("path") {
        None | Some(Json::Null) => Ok("."),
        Some(value) => value
            .as_str()
            .ok_or_else(|| "Argument `path` must be a string".to_string()),
    }
}

fn bool_arg(args: &Json, name: &str, default: bool) -> Result<bool, String> {
    match args.get(name) {
        None | Some(Json::Null) => Ok(default),
        Some(value) => value
            .as_bool()
            .ok_or_else(|| format!("Argument `{name}` must be a boolean")),
    }
}

// ---------------------------------------------------------------------------
// File loading and cache
// ---------------------------------------------------------------------------

struct Document {
    flat: FlatJson,
    // Row index of each top-level value.
    docs: Vec<Index>,
    // The original text of a YAML file. Unlike for JSON, `flat` does not keep
    // enough of it to run queries on.
    yaml_source: Option<String>,
    modified: Option<SystemTime>,
    len: u64,
}

impl Server {
    // Returns the parsed file, reparsing only if mtime or length changed.
    fn load(&mut self, file: &str) -> Result<&Document, String> {
        let path = fs::canonicalize(file).map_err(|err| format!("Cannot open {file}: {err}"))?;
        let meta = fs::metadata(&path).map_err(|err| format!("Cannot read {file}: {err}"))?;
        let (modified, len) = (meta.modified().ok(), meta.len());

        let fresh = self
            .cache
            .get(&path)
            .is_some_and(|doc| doc.modified == modified && doc.len == len);
        if !fresh {
            let text =
                fs::read_to_string(&path).map_err(|err| format!("Cannot read {file}: {err}"))?;
            let is_yaml = matches!(
                path.extension().and_then(|ext| ext.to_str()),
                Some("yaml" | "yml")
            );
            let yaml_source = is_yaml.then(|| text.clone());
            let parsed = if is_yaml {
                flatjson::parse_top_level_yaml(text)
            } else {
                flatjson::parse_top_level_json(text)
            };
            let flat = parsed.map_err(|err| format!("Cannot parse {file}: {err}"))?;
            let doc = Document::new(flat, yaml_source, modified, len);
            self.cache.insert(path.clone(), doc);
        }

        Ok(&self.cache[&path])
    }
}

// ---------------------------------------------------------------------------
// Paths
// ---------------------------------------------------------------------------

#[derive(Debug, PartialEq)]
enum Segment {
    // `.key` or `["key"]`.
    Key(String),
    // `[...]` holding something other than a string literal: an array index,
    // or a non-string YAML key such as `[true]`.
    Bracket(String),
}

impl Segment {
    fn describe(&self) -> String {
        match self {
            Segment::Key(key) => format!("{key:?}"),
            Segment::Bracket(raw) => format!("[{raw}]"),
        }
    }
}

fn parse_path(path: &str) -> Result<Vec<Segment>, String> {
    let path = path.trim();
    let error = |pos: usize, message: &str| {
        let column = path[..pos].chars().count() + 1;
        format!("Invalid path {path:?}: {message} at column {column}")
    };

    // jless's `:goto` accepts paths prefixed with `input`.
    let mut pos = match path.strip_prefix("input") {
        Some(rest) if rest.is_empty() || rest.starts_with(['.', '[']) => "input".len(),
        _ => 0,
    };
    let mut segments = Vec::new();

    while pos < path.len() {
        let rest = &path[pos..];
        if let Some(after) = rest.strip_prefix('.') {
            // A lone `.` is the root, and `.[` is accepted as a separator.
            let end = after.find(['.', '[']).unwrap_or(after.len());
            if end > 0 {
                segments.push(Segment::Key(after[..end].to_string()));
            } else if !after.is_empty() && !after.starts_with('[') {
                return Err(error(pos + 1, "empty key"));
            }
            pos += 1 + end;
        } else if rest.starts_with('[') {
            let (segment, len) =
                parse_bracket(rest).map_err(|(offset, message)| error(pos + offset, &message))?;
            segments.push(segment);
            pos += len;
        } else if pos == 0 {
            // Tolerate a leading bare key: `users[0].name`.
            let end = rest.find(['.', '[']).unwrap_or(rest.len());
            segments.push(Segment::Key(rest[..end].to_string()));
            pos += end;
        } else {
            return Err(error(pos, "expected '.' or '['"));
        }
    }

    Ok(segments)
}

// Parses a `[...]` segment at the start of `rest`. Returns the segment and the
// bytes consumed, or the byte offset and message of a syntax error.
fn parse_bracket(rest: &str) -> Result<(Segment, usize), (usize, String)> {
    let body = &rest[1..];

    if body.starts_with('"') {
        let mut strings = serde_json::Deserializer::from_str(body).into_iter::<String>();
        let key = match strings.next() {
            Some(Ok(key)) => key,
            Some(Err(err)) => return Err((1, format!("invalid string literal ({err})"))),
            None => return Err((1, "unterminated string literal".to_string())),
        };
        let end = 1 + strings.byte_offset();
        if !rest[end..].starts_with(']') {
            return Err((end, "expected ']'".to_string()));
        }
        return Ok((Segment::Key(key), end + 1));
    }

    let close = body
        .find(']')
        .ok_or((rest.len(), "missing closing ']'".to_string()))?;
    Ok((
        Segment::Bracket(body[..close].trim().to_string()),
        close + 2,
    ))
}

// ---------------------------------------------------------------------------
// Tree access
// ---------------------------------------------------------------------------

// A position in a document. `Root` is the virtual list of top-level values and
// only exists when the file holds more than one.
#[derive(Clone, Copy)]
enum Node {
    Root,
    Row(Index),
}

enum Shape {
    Object,
    Array,
    Scalar(&'static str),
}

fn some(index: OptionIndex) -> Option<Index> {
    match index {
        OptionIndex::Index(index) => Some(index),
        OptionIndex::Nil => None,
    }
}

impl Document {
    fn new(
        flat: FlatJson,
        yaml_source: Option<String>,
        modified: Option<SystemTime>,
        len: u64,
    ) -> Self {
        let mut docs = vec![0];
        while let Some(next) = some(flat[docs[docs.len() - 1]].next_sibling) {
            docs.push(next);
        }
        Document {
            flat,
            docs,
            yaml_source,
            modified,
            len,
        }
    }

    fn root(&self) -> Node {
        if self.docs.len() > 1 {
            Node::Root
        } else {
            Node::Row(0)
        }
    }

    fn shape(&self, node: Node) -> Shape {
        let Node::Row(index) = node else {
            return Shape::Array;
        };
        match &self.flat[index].value {
            FlatValue::Null => Shape::Scalar("null"),
            FlatValue::Boolean => Shape::Scalar("a boolean"),
            FlatValue::Number => Shape::Scalar("a number"),
            FlatValue::String => Shape::Scalar("a string"),
            FlatValue::EmptyObject => Shape::Object,
            FlatValue::EmptyArray => Shape::Array,
            FlatValue::OpenContainer { container_type, .. }
            | FlatValue::CloseContainer { container_type, .. } => match container_type {
                ContainerType::Object => Shape::Object,
                ContainerType::Array => Shape::Array,
            },
        }
    }

    // O(1): the closing row knows its last child, whose position is the count - 1.
    fn child_count(&self, node: Node) -> usize {
        match node {
            Node::Root => self.docs.len(),
            Node::Row(index) => match some(self.flat[index].pair_index()) {
                Some(close) => {
                    let last = self.flat[close].last_child().unwrap();
                    self.flat[last].index_in_parent + 1
                }
                None => 0,
            },
        }
    }

    // Walks from whichever end is closer. Requires `i < len`.
    fn nth_child(&self, node: Node, i: usize, len: usize) -> Index {
        let Node::Row(index) = node else {
            return self.docs[i];
        };
        let row = &self.flat[index];
        if i < len / 2 {
            let mut child = row.first_child().unwrap();
            for _ in 0..i {
                child = self.flat[child].next_sibling.unwrap();
            }
            child
        } else {
            let mut child = self.flat[row.pair_index().unwrap()].last_child().unwrap();
            for _ in 0..len - 1 - i {
                child = self.flat[child].prev_sibling.unwrap();
            }
            child
        }
    }

    fn children_from(&self, node: Node, start: usize, count: usize) -> Vec<Index> {
        let len = self.child_count(node);
        if start >= len {
            return Vec::new();
        }
        std::iter::successors(Some(self.nth_child(node, start, len)), |&index| {
            some(self.flat[index].next_sibling)
        })
        .take(count)
        .collect()
    }

    fn key_text(&self, index: Index) -> &str {
        &self.flat.1[self.flat[index].key_range.clone().unwrap()]
    }

    // Keys print bare when they are identifiers, otherwise as written in the file
    // (a JSON string literal). Array items print as `[i]`.
    fn label(&self, index: Index) -> String {
        let row = &self.flat[index];
        if row.key_range.is_none() {
            return format!("[{}]", row.index_in_parent);
        }
        let text = self.key_text(index);
        match text.strip_prefix('"').and_then(|t| t.strip_suffix('"')) {
            Some(inner) if js_identifier().is_match(inner) => inner.to_string(),
            _ => text.to_string(),
        }
    }

    fn path_of(&self, node: Node) -> String {
        let Node::Row(index) = node else {
            return ".".to_string();
        };
        match self
            .flat
            .build_path_to_node(PathType::DotWithTopLevelIndex, index)
        {
            Ok(path) if !path.is_empty() => path,
            _ => ".".to_string(),
        }
    }

    fn resolve(&self, path: &str) -> Result<Node, String> {
        let mut node = self.root();
        for segment in parse_path(path)? {
            node = self.step(node, &segment)?;
        }
        Ok(node)
    }

    fn step(&self, node: Node, segment: &Segment) -> Result<Node, String> {
        match self.shape(node) {
            Shape::Scalar(kind) => Err(format!(
                "{} is {kind}, cannot index into it",
                self.path_of(node)
            )),
            Shape::Array => self.step_into_array(node, segment),
            Shape::Object => self.step_into_object(node, segment),
        }
    }

    fn step_into_array(&self, node: Node, segment: &Segment) -> Result<Node, String> {
        let path = self.path_of(node);
        let Segment::Bracket(raw) = segment else {
            return Err(format!(
                "{path} is an array, cannot look up key {}; use [N] indices",
                segment.describe()
            ));
        };
        let requested: i64 = raw
            .parse()
            .map_err(|_| format!("{path} is an array; expected an index like [0], got [{raw}]"))?;

        let len = self.child_count(node);
        let resolved = if requested < 0 {
            len as i64 + requested
        } else {
            requested
        };
        if resolved < 0 || resolved >= len as i64 {
            return Err(format!(
                "Index [{requested}] out of range at {path} (length {len})"
            ));
        }
        Ok(Node::Row(self.nth_child(node, resolved as usize, len)))
    }

    fn step_into_object(&self, node: Node, segment: &Segment) -> Result<Node, String> {
        let Node::Row(index) = node else {
            unreachable!("the virtual root is an array");
        };
        let children = self.children_from(node, 0, usize::MAX);
        if let Some(&child) = children
            .iter()
            .find(|&&child| key_matches(self.key_text(child), segment))
        {
            return Ok(Node::Row(child));
        }

        let path = self.path_of(Node::Row(index));
        let missing = segment.describe();
        if children.is_empty() {
            return Err(format!("No key {missing} at {path}. The object is empty"));
        }
        let mut keys: Vec<String> = children
            .iter()
            .take(MAX_LISTED_KEYS)
            .map(|&child| self.label(child))
            .collect();
        if children.len() > MAX_LISTED_KEYS {
            keys.push("…".to_string());
        }
        Err(format!(
            "No key {missing} at {path}. Available keys ({}): {}",
            children.len(),
            keys.join(", ")
        ))
    }
}

// The content of the string literal `literal` with escapes resolved, or None if
// it is not a quoted string.
fn unescape_literal(literal: &str) -> Option<Cow<'_, str>> {
    let inner = literal.strip_prefix('"')?.strip_suffix('"')?;
    if !inner.contains('\\') {
        return Some(Cow::Borrowed(inner));
    }
    // YAML strings are not escaped, so fall back to the raw text.
    Some(serde_json::from_str::<String>(literal).map_or(Cow::Borrowed(inner), Cow::Owned))
}

// `key_text` is the key as written in the file: a JSON string literal, or
// `[...]` for non-string YAML keys.
fn key_matches(key_text: &str, segment: &Segment) -> bool {
    match segment {
        Segment::Key(want) => unescape_literal(key_text).is_some_and(|key| key == *want),
        Segment::Bracket(raw) => {
            key_text.strip_prefix('[').and_then(|t| t.strip_suffix(']')) == Some(raw.as_str())
        }
    }
}

// ---------------------------------------------------------------------------
// Value rendering
// ---------------------------------------------------------------------------

fn human_size(bytes: usize) -> Option<String> {
    if bytes < 1024 {
        None
    } else if bytes < 1024 * 1024 {
        Some(format!("{} KB", (bytes + 512) / 1024))
    } else {
        Some(format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0)))
    }
}

fn plural(count: usize, singular: &str, plural: &str) -> String {
    format!("{count} {}", if count == 1 { singular } else { plural })
}

fn exceeds(text: &str, max_chars: usize) -> bool {
    text.chars().take(max_chars + 1).count() > max_chars
}

// Truncates the JSON string literal `literal` to `max` characters, keeping
// escape sequences whole. Returns None if it already fits.
fn truncate_string_literal(literal: &str, max: usize) -> Option<String> {
    let inner = literal.strip_prefix('"')?.strip_suffix('"')?;
    let mut count = 0;
    let mut cut = None;
    let mut chars = inner.char_indices();
    while let Some((offset, ch)) = chars.next() {
        if count == max {
            cut.get_or_insert(offset);
        }
        count += 1;
        if ch == '\\' && chars.next().map(|(_, escaped)| escaped) == Some('u') {
            chars.nth(3);
        }
    }
    let cut = cut?;
    Some(format!("\"{}…\" (+{} chars)", &inner[..cut], count - max))
}

impl Document {
    // `{6 keys}`, `[1203 items, 48 KB]`, `{}`, `[]`, `[3 documents, 1.2 MB]`.
    fn summary(&self, node: Node) -> String {
        let count = self.child_count(node);
        let (is_object, noun, bytes) = match (node, self.shape(node)) {
            (Node::Root, _) => (
                false,
                plural(count, "document", "documents"),
                self.flat.1.len(),
            ),
            (Node::Row(index), Shape::Object) => (
                true,
                plural(count, "key", "keys"),
                self.flat[index].range.len(),
            ),
            (Node::Row(index), _) => (
                false,
                plural(count, "item", "items"),
                self.flat[index].range.len(),
            ),
        };
        let (open, close) = if is_object { ("{", "}") } else { ("[", "]") };
        if count == 0 {
            return format!("{open}{close}");
        }
        match human_size(bytes) {
            Some(size) => format!("{open}{noun}, {size}{close}"),
            None => format!("{open}{noun}{close}"),
        }
    }

    // A one-line description of the value: raw JSON for primitives (long
    // strings truncated), a summary for containers.
    fn describe(&self, node: Node, max_string: usize) -> String {
        match (node, self.shape(node)) {
            (Node::Row(index), Shape::Scalar(_)) => {
                let text = &self.flat.1[self.flat[index].range.clone()];
                truncate_string_literal(text, max_string).unwrap_or_else(|| text.to_string())
            }
            _ => self.summary(node),
        }
    }
}

// ---------------------------------------------------------------------------
// Tool: get
// ---------------------------------------------------------------------------

fn tool_get(server: &mut Server, args: &Json) -> Result<String, String> {
    let file = str_arg(args, "file")?;
    let paths: Vec<&str> = args
        .get("paths")
        .and_then(Json::as_array)
        .and_then(|paths| paths.iter().map(Json::as_str).collect())
        .filter(|paths: &Vec<&str>| !paths.is_empty())
        .ok_or("Argument `paths` is required and must be a non-empty array of strings")?;
    let max_chars = usize_arg(args, "max_chars", 20_000)?;
    let pretty = bool_arg(args, "pretty", false)?;

    let doc = server.load(file)?;
    let results: Vec<Result<String, String>> = paths
        .iter()
        .map(|path| doc.get_one(path, max_chars, pretty))
        .collect();

    if results.iter().all(Result::is_err) {
        return Err(join_results(paths, results));
    }
    Ok(join_results(paths, results))
}

fn join_results(paths: Vec<&str>, results: Vec<Result<String, String>>) -> String {
    paths
        .iter()
        .zip(results)
        .map(|(path, result)| match result {
            Ok(block) => block,
            Err(message) => format!("{path} = error: {message}"),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

impl Document {
    fn get_one(&self, path: &str, max_chars: usize, pretty: bool) -> Result<String, String> {
        let node = self.resolve(path)?;
        let canonical = self.path_of(node);

        let compact = match node {
            Node::Root => &self.flat.1[..],
            Node::Row(index) => &self.flat.1[self.flat[index].range.clone()],
        };
        let too_large = |summary: String| {
            let advice = if matches!(self.shape(node), Shape::Scalar(_)) {
                "raise max_chars to read the full string"
            } else {
                "use outline, a deeper path, or a larger max_chars"
            };
            format!("{canonical} = {summary}; exceeds max_chars ({max_chars}), {advice}")
        };

        if exceeds(compact, max_chars) {
            return Ok(too_large(self.describe(node, DEFAULT_MAX_STRING)));
        }
        if !pretty {
            return Ok(format!("{canonical} = {compact}"));
        }

        let rows = match node {
            Node::Root => self.docs.clone(),
            Node::Row(index) => vec![index],
        };
        let mut rendered = Vec::with_capacity(rows.len());
        for index in rows {
            let text = self
                .flat
                .pretty_printed_value(index)
                .map_err(|err| err.to_string())?;
            rendered.push(text.trim_end().to_string());
        }
        let rendered = rendered.join("\n");

        if exceeds(&rendered, max_chars) {
            return Ok(too_large(self.describe(node, DEFAULT_MAX_STRING)));
        }
        Ok(format!("{canonical} = {rendered}"))
    }
}

// ---------------------------------------------------------------------------
// Tool: outline
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct OutlineOptions {
    depth: usize,
    limit: usize,
    offset: usize,
    max_string: usize,
}

fn tool_outline(server: &mut Server, args: &Json) -> Result<String, String> {
    let file = str_arg(args, "file")?;
    let path = path_arg(args)?;
    let options = OutlineOptions {
        depth: usize_arg(args, "depth", 2)?,
        limit: usize_arg(args, "limit", 20)?,
        offset: usize_arg(args, "offset", 0)?,
        max_string: usize_arg(args, "max_string", DEFAULT_MAX_STRING)?,
    };

    let doc = server.load(file)?;
    let node = doc.resolve(path)?;
    doc.outline(node, options)
}

impl Document {
    fn outline(&self, node: Node, options: OutlineOptions) -> Result<String, String> {
        let len = self.child_count(node);
        if options.offset > 0 && options.offset >= len {
            return Err(format!(
                "offset {} is past the end of {} ({})",
                options.offset,
                self.path_of(node),
                self.summary(node)
            ));
        }

        let mut out = format!(
            "{}: {}\n",
            self.path_of(node),
            self.describe(node, options.max_string)
        );
        if options.depth > 0 {
            self.write_children(&mut out, node, options, 1, options.offset);
        }
        out.truncate(out.trim_end().len());
        Ok(out)
    }

    // Writes the children of `node` starting at `start`; `level` is their
    // depth below the outline target (1 = the target's own children).
    fn write_children(
        &self,
        out: &mut String,
        node: Node,
        options: OutlineOptions,
        level: usize,
        start: usize,
    ) {
        let len = self.child_count(node);
        let shown = self.children_from(node, start, options.limit);
        let indent = "  ".repeat(level);
        let noun = |count: usize| match (node, self.shape(node)) {
            (Node::Root, _) if count == 1 => "document",
            (Node::Root, _) => "documents",
            (_, Shape::Object) if count == 1 => "key",
            (_, Shape::Object) => "keys",
            _ if count == 1 => "item",
            _ => "items",
        };

        if let (true, Some(&first_shown)) = (start > 0, shown.first()) {
            let first = self.nth_child(node, 0, len);
            let last = some(self.flat[first_shown].prev_sibling).unwrap();
            let _ = writeln!(
                out,
                "{indent}… {start} earlier {} ({})",
                noun(start),
                self.label_range(first, last)
            );
        }

        for &child in &shown {
            let child_node = Node::Row(child);
            let _ = writeln!(
                out,
                "{indent}{}: {}",
                self.label(child),
                self.describe(child_node, options.max_string)
            );
            if level < options.depth && self.child_count(child_node) > 0 {
                self.write_children(out, child_node, options, level + 1, 0);
            }
        }

        let hidden_from = start + shown.len();
        if hidden_from < len {
            let first = self.nth_child(node, hidden_from, len);
            let last = self.nth_child(node, len - 1, len);
            let hint = if level == 1 {
                format!("use offset={hidden_from}")
            } else {
                format!("use path={} offset={hidden_from}", self.path_of(node))
            };
            let _ = writeln!(
                out,
                "{indent}… {} more {} ({}); {hint}",
                len - hidden_from,
                noun(len - hidden_from),
                self.label_range(first, last)
            );
        }
    }

    fn label_range(&self, first: Index, last: Index) -> String {
        if first == last {
            self.label(first)
        } else {
            format!("{}..{}", self.label(first), self.label(last))
        }
    }
}

// ---------------------------------------------------------------------------
// Tool: schema
// ---------------------------------------------------------------------------

const EXAMPLE_MAX_STRING: usize = 40;

const NULL: usize = 0;
const OBJECT: usize = 4;
const ARRAY: usize = 5;
const TYPE_NAMES: [&str; 6] = ["null", "boolean", "number", "string", "object", "array"];

// The merged shape of every value seen at one position in the tree.
#[derive(Default)]
struct SchemaNode {
    count: usize,
    // Occurrences per type, indexed like `TYPE_NAMES`.
    types: [usize; 6],
    // Shortest and longest array seen.
    lengths: Option<(usize, usize)>,
    // The first non-null primitive seen, as `describe` prints it.
    example: Option<String>,
    // Keys in first-seen order with their display labels.
    fields: Vec<(String, SchemaNode)>,
    field_slots: HashMap<String, usize>,
    element: Option<Box<SchemaNode>>,
}

impl SchemaNode {
    fn field(&mut self, name: &str, label: impl FnOnce() -> String) -> &mut SchemaNode {
        let slot = match self.field_slots.get(name) {
            Some(&slot) => slot,
            None => {
                self.fields.push((label(), SchemaNode::default()));
                self.field_slots
                    .insert(name.to_string(), self.fields.len() - 1);
                self.fields.len() - 1
            }
        };
        &mut self.fields[slot].1
    }

    fn note_length(&mut self, len: usize) {
        let (min, max) = self.lengths.unwrap_or((len, len));
        self.lengths = Some((min.min(len), max.max(len)));
    }

    fn array_name(&self) -> String {
        match self.lengths {
            Some((min, max)) if min != max => format!("array[{min}..{max}]"),
            Some((len, _)) => format!("array[{len}]"),
            None => "array".to_string(),
        }
    }

    // `parent_objects` is the number of objects this node's key was looked up
    // in, or None for array elements.
    fn write(
        &self,
        out: &mut String,
        label: &str,
        parent_objects: Option<usize>,
        level: usize,
        max_keys: usize,
    ) {
        let mut present: Vec<(usize, usize)> = (0..TYPE_NAMES.len())
            .filter(|&kind| self.types[kind] > 0)
            .map(|kind| (kind, self.types[kind]))
            .collect();
        // Stable, so equally frequent types keep their `TYPE_NAMES` order.
        present.sort_by_key(|&(_, count)| std::cmp::Reverse(count));

        let names: Vec<String> = present
            .iter()
            .map(|&(kind, _)| match kind {
                ARRAY => self.array_name(),
                _ => TYPE_NAMES[kind].to_string(),
            })
            .collect();
        let mut notes: Vec<String> = present
            .iter()
            .skip(1)
            .map(|&(kind, count)| format!("{} {count}×", TYPE_NAMES[kind]))
            .collect();
        let mut marker = "";
        if let Some(parents) = parent_objects.filter(|&parents| self.count < parents) {
            marker = "?";
            notes.push(format!("in {}/{parents}", self.count));
        }

        let indent = "  ".repeat(level);
        let _ = write!(out, "{indent}{label}{marker}: {}", names.join("|"));
        if !notes.is_empty() {
            let _ = write!(out, " ({})", notes.join(", "));
        }
        if let Some(example) = &self.example {
            let _ = write!(out, "  e.g. {example}");
        }
        out.push('\n');

        for (key, field) in self.fields.iter().take(max_keys) {
            field.write(out, key, Some(self.types[OBJECT]), level + 1, max_keys);
        }
        if self.fields.len() > max_keys {
            let hidden = plural(self.fields.len() - max_keys, "more key", "more keys");
            let _ = writeln!(out, "{indent}  … {hidden}");
        }
        if let Some(element) = &self.element {
            element.write(out, "[]", None, level + 1, max_keys);
        }
    }
}

fn tool_schema(server: &mut Server, args: &Json) -> Result<String, String> {
    let file = str_arg(args, "file")?;
    let path = path_arg(args)?;
    let max_depth = usize_arg(args, "max_depth", 6)?;
    let max_keys = usize_arg(args, "max_keys", 50)?;

    let doc = server.load(file)?;
    let node = doc.resolve(path)?;
    Ok(doc.schema(node, max_depth, max_keys))
}

impl Document {
    fn child_rows(&self, index: Index) -> impl Iterator<Item = Index> + '_ {
        std::iter::successors(some(self.flat[index].first_child()), |&child| {
            some(self.flat[child].next_sibling)
        })
    }

    fn schema(&self, node: Node, max_depth: usize, max_keys: usize) -> String {
        let mut shape = SchemaNode::default();
        match node {
            Node::Row(index) => self.observe(&mut shape, index, max_depth),
            Node::Root => {
                shape.count = 1;
                shape.types[ARRAY] = 1;
                shape.note_length(self.docs.len());
                if max_depth > 0 {
                    let element = shape.element.get_or_insert_default();
                    for &doc in &self.docs {
                        self.observe(element, doc, max_depth - 1);
                    }
                }
            }
        }

        let mut out = String::new();
        shape.write(&mut out, &self.path_of(node), None, 0, max_keys);
        out.truncate(out.trim_end().len());
        out
    }

    // Merges the value at `index` into `shape`; `depth_left` is how many levels
    // below it to descend into.
    fn observe(&self, shape: &mut SchemaNode, index: Index, depth_left: usize) {
        let kind = match &self.flat[index].value {
            FlatValue::Null => NULL,
            FlatValue::Boolean => 1,
            FlatValue::Number => 2,
            FlatValue::String => 3,
            FlatValue::EmptyObject => OBJECT,
            FlatValue::EmptyArray => ARRAY,
            FlatValue::OpenContainer { container_type, .. } => match container_type {
                ContainerType::Object => OBJECT,
                ContainerType::Array => ARRAY,
            },
            FlatValue::CloseContainer { .. } => unreachable!("closing rows are not values"),
        };
        shape.count += 1;
        shape.types[kind] += 1;

        match kind {
            OBJECT if depth_left > 0 => {
                for child in self.child_rows(index) {
                    let name = self.key_name(child);
                    let field = shape.field(&name, || self.label(child));
                    self.observe(field, child, depth_left - 1);
                }
            }
            ARRAY => {
                shape.note_length(self.child_count(Node::Row(index)));
                if depth_left > 0 {
                    for child in self.child_rows(index) {
                        let element = shape.element.get_or_insert_default();
                        self.observe(element, child, depth_left - 1);
                    }
                }
            }
            NULL | OBJECT => {}
            _ => {
                if shape.example.is_none() {
                    shape.example = Some(self.describe(Node::Row(index), EXAMPLE_MAX_STRING));
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Tool: search
// ---------------------------------------------------------------------------

struct SearchOptions {
    keys: bool,
    values: bool,
    limit: usize,
    offset: usize,
    max_string: usize,
}

fn tool_search(server: &mut Server, args: &Json) -> Result<String, String> {
    let file = str_arg(args, "file")?;
    let query = str_arg(args, "query")?;
    let path = path_arg(args)?;
    let use_regex = bool_arg(args, "regex", false)?;
    let case_sensitive = bool_arg(args, "case_sensitive", false)?;
    let (keys, values) = match args.get("match") {
        None | Some(Json::Null) => (true, true),
        Some(value) => match value.as_str() {
            Some("keys") => (true, false),
            Some("values") => (false, true),
            Some("both") => (true, true),
            _ => return Err("Argument `match` must be \"keys\", \"values\" or \"both\"".into()),
        },
    };
    let options = SearchOptions {
        keys,
        values,
        limit: usize_arg(args, "limit", 50)?,
        offset: usize_arg(args, "offset", 0)?,
        max_string: usize_arg(args, "max_string", DEFAULT_MAX_STRING)?,
    };

    let pattern = if use_regex {
        query.to_string()
    } else {
        regex::escape(query)
    };
    let regex = regex::RegexBuilder::new(&pattern)
        .case_insensitive(!case_sensitive)
        .build()
        .map_err(|err| format!("Invalid regex {query:?}: {err}"))?;

    let doc = server.load(file)?;
    let node = doc.resolve(path)?;
    doc.search(node, query, &regex, &options)
}

impl Document {
    // The key with escapes resolved; non-string YAML keys as written.
    fn key_name(&self, index: Index) -> Cow<'_, str> {
        let text = self.key_text(index);
        unescape_literal(text).unwrap_or(Cow::Borrowed(text))
    }

    // The text a search matches against: string content, or the raw text of
    // other primitives. Containers have none.
    fn value_text(&self, index: Index) -> Option<Cow<'_, str>> {
        let row = &self.flat[index];
        let text = &self.flat.1[row.range.clone()];
        match row.value {
            FlatValue::String => Some(unescape_literal(text).unwrap_or(Cow::Borrowed(text))),
            FlatValue::Null | FlatValue::Boolean | FlatValue::Number => Some(Cow::Borrowed(text)),
            _ => None,
        }
    }

    // The rows below `node`; a primitive is searched as itself.
    fn search_rows(&self, node: Node) -> std::ops::Range<usize> {
        match node {
            Node::Root => 0..self.flat.0.len(),
            Node::Row(index) => match (self.shape(node), some(self.flat[index].pair_index())) {
                (Shape::Scalar(_), _) => index..index + 1,
                (_, Some(close)) => index + 1..close,
                (_, None) => index + 1..index + 1,
            },
        }
    }

    fn search(
        &self,
        node: Node,
        query: &str,
        regex: &regex::Regex,
        options: &SearchOptions,
    ) -> Result<String, String> {
        let window = options.offset..options.offset.saturating_add(options.limit);
        let mut total = 0;
        // Row and whether its key matched, for the matches on the requested page.
        let mut page = Vec::new();

        for index in self.search_rows(node) {
            if self.flat[index].is_closing_of_container() {
                continue;
            }
            let key_matched = options.keys
                && self.flat[index].key_range.is_some()
                && regex.is_match(&self.key_name(index));
            let value_matched = options.values
                && self
                    .value_text(index)
                    .is_some_and(|text| regex.is_match(&text));
            if !key_matched && !value_matched {
                continue;
            }
            if window.contains(&total) {
                page.push((index, key_matched, value_matched));
            }
            total += 1;
        }

        let scope = self.path_of(node);
        let searched = match (options.keys, options.values) {
            (true, false) => "keys",
            (false, true) => "values",
            _ => "keys and values",
        };
        if total == 0 {
            return Ok(format!(
                "No matches for {query:?} in {scope} (searched {searched})"
            ));
        }
        if options.offset >= total {
            return Err(format!(
                "offset {} is past the last match ({} for {query:?} in {scope})",
                options.offset,
                plural(total, "match", "matches")
            ));
        }

        let mut out = format!(
            "{} for {query:?} in {scope}",
            plural(total, "match", "matches")
        );
        if let (Some(_), true) = (page.first(), page.len() < total) {
            let _ = write!(
                out,
                " (showing {}..{})",
                options.offset + 1,
                options.offset + page.len()
            );
        }
        out.push('\n');

        for &(index, key_matched, value_matched) in &page {
            let tag = match (key_matched, value_matched) {
                (true, true) => " (key, value)",
                (true, false) => " (key)",
                _ => "",
            };
            let _ = writeln!(
                out,
                "{}{tag}: {}",
                self.path_of(Node::Row(index)),
                self.describe(Node::Row(index), options.max_string)
            );
        }
        let next = options.offset + page.len();
        if next < total {
            let _ = writeln!(out, "… use offset={next} for more");
        }
        out.truncate(out.trim_end().len());
        Ok(out)
    }
}

// ---------------------------------------------------------------------------
// Tool: query
// ---------------------------------------------------------------------------

fn tool_query(server: &mut Server, args: &Json) -> Result<String, String> {
    let file = str_arg(args, "file")?;
    let filter = str_arg(args, "filter")?;
    let limit = usize_arg(args, "limit", 50)?;
    let offset = usize_arg(args, "offset", 0)?;
    let max_chars = usize_arg(args, "max_chars", 20_000)?;

    let doc = server.load(file)?;
    let (text, format) = match &doc.yaml_source {
        Some(source) => (source, DataFormat::Yaml),
        None => (&doc.flat.1, DataFormat::Json),
    };

    let mut seen = 0;
    let mut chars = 0;
    let mut lines = Vec::new();
    let mut has_more = false;
    let outcome = query::run(filter, text, format, |json| {
        seen += 1;
        if seen <= offset {
            return ControlFlow::Continue(());
        }
        let len = json.chars().count();
        if lines.len() == limit || (!lines.is_empty() && chars + len > max_chars) {
            has_more = true;
            return ControlFlow::Break(());
        }
        chars += len;
        lines.push(if len > max_chars {
            summarize_result(json, max_chars)
        } else {
            json
        });
        ControlFlow::Continue(())
    });

    match outcome {
        Err(err) if lines.is_empty() => return Err(err),
        Err(err) => lines.push(format!("… stopped by an error: {err}")),
        Ok(()) if has_more => {
            lines.push(format!("… use offset={} for more", offset + lines.len()));
        }
        Ok(()) if seen == 0 => return Ok("No results".to_string()),
        Ok(()) if lines.is_empty() => {
            return Err(format!(
                "offset {offset} is past the last result ({})",
                plural(seen, "result", "results")
            ));
        }
        Ok(()) => {}
    }
    Ok(lines.join("\n"))
}

fn summarize_result(json: String, max_chars: usize) -> String {
    let summary = match flatjson::parse_top_level_json(json) {
        Ok(flat) => {
            let result = Document::new(flat, None, None, 0);
            result.describe(result.root(), DEFAULT_MAX_STRING)
        }
        Err(err) => format!("unreadable result ({err})"),
    };
    format!(
        "{summary}; exceeds max_chars ({max_chars}), use a more specific filter or a larger max_chars"
    )
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    struct TempFile(PathBuf);

    impl TempFile {
        fn new(name: &str, content: &str) -> Self {
            let path =
                std::env::temp_dir().join(format!("jless-mcp-{}-{name}", std::process::id()));
            fs::write(&path, content).unwrap();
            TempFile(path)
        }

        fn path(&self) -> &str {
            self.0.to_str().unwrap()
        }
    }

    impl Drop for TempFile {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.0);
        }
    }

    fn call(server: &mut Server, tool: &str, arguments: Json) -> (String, bool) {
        let message = json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": tool, "arguments": arguments},
        });
        let response = handle_message(server, &message).unwrap();
        let result = &response["result"];
        (
            result["content"][0]["text"].as_str().unwrap().to_string(),
            result["isError"].as_bool().unwrap(),
        )
    }

    fn doc_from_json(text: &str) -> Document {
        Document::new(
            flatjson::parse_top_level_json(text.to_string()).unwrap(),
            None,
            None,
            0,
        )
    }

    fn resolved_path(doc: &Document, path: &str) -> String {
        doc.path_of(doc.resolve(path).unwrap())
    }

    #[test]
    fn parses_path_syntax() {
        assert_eq!(parse_path(".").unwrap(), vec![]);
        assert_eq!(parse_path("").unwrap(), vec![]);
        assert_eq!(parse_path("input").unwrap(), vec![]);
        assert_eq!(
            parse_path("input.a[0][-1][\"b c\"].d").unwrap(),
            vec![
                Segment::Key("a".into()),
                Segment::Bracket("0".into()),
                Segment::Bracket("-1".into()),
                Segment::Key("b c".into()),
                Segment::Key("d".into()),
            ]
        );
        assert_eq!(
            parse_path(r#".["q\"uote\u0041"]"#).unwrap(),
            vec![Segment::Key("q\"uoteA".into())]
        );
        assert_eq!(
            parse_path("users[0]").unwrap(),
            vec![Segment::Key("users".into()), Segment::Bracket("0".into())]
        );
    }

    #[test]
    fn path_syntax_errors_report_column() {
        for (path, expected) in [
            (".a[0", "missing closing ']' at column 5"),
            (".a..b", "empty key at column 4"),
            (r#".a["b"x]"#, "expected ']' at column 7"),
            (".a[0]b", "expected '.' or '[' at column 6"),
        ] {
            let err = parse_path(path).unwrap_err();
            assert!(err.contains(expected), "{path}: {err}");
        }
    }

    #[test]
    fn resolves_keys_with_escapes_and_negative_indices() {
        let doc = doc_from_json(r#"{"a b": {"q\"x": [10, 20, 30]}, "\u0041": 1}"#);
        assert_eq!(
            resolved_path(&doc, r#"["a b"]["q\"x"][-1]"#),
            r#"["a b"]["q\"x"][2]"#
        );
        // The canonical path keeps the key as written in the file.
        assert_eq!(resolved_path(&doc, ".A"), r#"["\u0041"]"#);
        assert_eq!(
            resolved_path(&doc, r#"["a b"]["q\"x"][0]"#),
            r#"["a b"]["q\"x"][0]"#
        );
    }

    #[test]
    fn resolution_errors_are_actionable() {
        let doc = doc_from_json(r#"{"users": [{"id": 1, "name": "a"}], "n": 5}"#);
        let err = |path: &str| doc.resolve(path).err().unwrap();

        assert_eq!(
            err(".users[0].nmae"),
            r#"No key "nmae" at .users[0]. Available keys (2): id, name"#
        );
        assert_eq!(
            err(".users[3]"),
            "Index [3] out of range at .users (length 1)"
        );
        assert_eq!(
            err(".users[-2]"),
            "Index [-2] out of range at .users (length 1)"
        );
        assert_eq!(err(".n.x"), ".n is a number, cannot index into it");
        assert!(err(".users.x").contains(".users is an array"));
        assert!(err(".users[x]").contains("expected an index"));
    }

    #[test]
    fn missing_key_lists_at_most_thirty_keys() {
        let body: Vec<String> = (0..40).map(|i| format!("\"k{i}\": {i}")).collect();
        let doc = doc_from_json(&format!("{{{}}}", body.join(",")));
        let err = doc.resolve(".nope").err().unwrap();
        assert!(err.contains("Available keys (40): k0, k1,"), "{err}");
        assert!(err.contains("k29, …"), "{err}");
        assert!(!err.contains("k30"), "{err}");
    }

    #[test]
    fn multi_document_root_is_a_list_of_documents() {
        let doc = doc_from_json("{\"a\": 1}\n[1, 2]\n3");
        assert_eq!(resolved_path(&doc, "."), ".");
        assert_eq!(resolved_path(&doc, "[1][-1]"), "[1][1]");
        assert_eq!(resolved_path(&doc, "[-1]"), "[2]");
        assert_eq!(resolved_path(&doc, "[0].a"), "[0].a");
        assert_eq!(
            doc.resolve("[3]").err().unwrap(),
            "Index [3] out of range at . (length 3)"
        );
        assert!(doc.resolve(".a").err().unwrap().contains("use [N] indices"));

        let single = doc_from_json("[5]");
        assert_eq!(resolved_path(&single, "[0]"), "[0]");
    }

    #[test]
    fn query_pages_results_and_summarizes_large_ones() {
        let file = TempFile::new(
            "query.json",
            r#"{"users": [{"id": 1, "age": 20}, {"id": 2, "age": 40}, {"id": 3, "age": 50}]}"#,
        );
        let mut server = Server::default();
        let mut query = |mut arguments: Json| {
            arguments["file"] = json!(file.path());
            call(&mut server, "query", arguments)
        };

        let ok = |text: &str| (text.to_string(), false);
        let adults = ".users[] | select(.age > 30) | {id}";
        assert_eq!(
            query(json!({"filter": adults})),
            ok("{\"id\":2}\n{\"id\":3}")
        );
        assert_eq!(
            query(json!({"filter": adults, "limit": 1})),
            ok("{\"id\":2}\n… use offset=1 for more")
        );
        assert_eq!(
            query(json!({"filter": adults, "limit": 1, "offset": 1})),
            ok("{\"id\":3}")
        );
        assert_eq!(
            query(json!({"filter": adults, "max_chars": 10})),
            ok("{\"id\":2}\n… use offset=1 for more")
        );
        assert_eq!(query(json!({"filter": "empty"})), ok("No results"));

        let (text, _) = query(json!({"filter": ".users, 1", "max_chars": 10}));
        assert!(
            text.starts_with("[3 items]; exceeds max_chars (10)")
                && text.ends_with("use offset=1 for more"),
            "{text}"
        );

        let (text, is_error) = query(json!({"filter": adults, "offset": 9}));
        assert!(is_error && text.contains("(2 results)"), "{text}");
        let (text, is_error) = query(json!({"filter": "nope"}));
        assert!(is_error && text.contains("undefined filter"), "{text}");
        let (text, is_error) = query(json!({"filter": "1, .users.x"}));
        assert!(
            !is_error && text.starts_with("1\n… stopped by an error"),
            "{text}"
        );
    }

    #[test]
    fn query_reads_yaml_from_its_source() {
        let file = TempFile::new("query.yaml", "- 'a \"b\"'\n- {k: true}\n");
        let (text, is_error) = call(
            &mut Server::default(),
            "query",
            json!({"file": file.path(), "filter": ".[]"}),
        );
        assert!(!is_error);
        assert_eq!(
            text,
            r#""a \"b\""
{"k":true}"#
        );
    }

    #[test]
    fn get_batches_paths_and_reports_errors_inline() {
        let file = TempFile::new("get-batch.json", r#"{"a": {"b": [1, 2]}, "s": "hi"}"#);
        let mut server = Server::default();

        let (text, is_error) = call(
            &mut server,
            "get",
            json!({"file": file.path(), "paths": [".a.b[-1]", ".nope", "."]}),
        );
        assert!(!is_error);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0], ".a.b[1] = 2");
        assert!(
            lines[1].starts_with(".nope = error: No key \"nope\" at .. Available keys (2): a, s")
        );
        assert_eq!(lines[2], r#". = { "a": { "b": [1, 2] }, "s": "hi" }"#);

        let (text, is_error) = call(
            &mut server,
            "get",
            json!({"file": file.path(), "paths": [".nope"]}),
        );
        assert!(is_error, "{text}");

        let (text, _) = call(
            &mut server,
            "get",
            json!({"file": file.path(), "paths": [".a"], "pretty": true}),
        );
        assert_eq!(text, ".a = {\n  \"b\": [\n    1,\n    2\n  ]\n}");
    }

    #[test]
    fn get_never_truncates_mid_json() {
        let items: Vec<String> = (0..500).map(|i| i.to_string()).collect();
        let file = TempFile::new(
            "get-max.json",
            &format!(
                "{{\"big\": [{}], \"s\": \"{}\"}}",
                items.join(","),
                "x".repeat(300)
            ),
        );
        let mut server = Server::default();

        let (text, is_error) = call(
            &mut server,
            "get",
            json!({"file": file.path(), "paths": [".big", ".s"], "max_chars": 100}),
        );
        assert!(!is_error);
        let lines: Vec<&str> = text.lines().collect();
        assert!(
            lines[0].starts_with(".big = [500 items, 2 KB]; exceeds max_chars (100), use outline"),
            "{text}"
        );
        assert!(
            lines[1].starts_with(".s = \"xxxx") && lines[1].contains("(+220 chars)"),
            "{text}"
        );
        assert!(lines[1].contains("raise max_chars"), "{text}");

        let (text, _) = call(
            &mut server,
            "get",
            json!({"file": file.path(), "paths": [".big[499]"], "max_chars": 3}),
        );
        assert_eq!(text, ".big[499] = 499");
    }

    #[test]
    fn outline_expands_to_depth_and_elides_by_limit() {
        let users: Vec<String> = (0..5)
            .map(|i| format!(r#"{{"id": {i}, "tags": ["a", "b"], "name": "n{i}"}}"#))
            .collect();
        let file = TempFile::new(
            "outline.json",
            &format!("{{\"users\": [{}]}}", users.join(",")),
        );
        let mut server = Server::default();

        let (text, is_error) = call(
            &mut server,
            "outline",
            json!({"file": file.path(), "path": ".users", "limit": 3}),
        );
        assert!(!is_error);
        assert_eq!(
            text,
            "\
.users: [5 items]
  [0]: {3 keys}
    id: 0
    tags: [2 items]
    name: \"n0\"
  [1]: {3 keys}
    id: 1
    tags: [2 items]
    name: \"n1\"
  [2]: {3 keys}
    id: 2
    tags: [2 items]
    name: \"n2\"
  … 2 more items ([3]..[4]); use offset=3"
        );

        // The limit applies to every container, and nested elisions say which
        // path to page.
        let (text, _) = call(
            &mut server,
            "outline",
            json!({"file": file.path(), "path": ".users[0]", "limit": 2, "depth": 1}),
        );
        assert_eq!(
            text,
            ".users[0]: {3 keys}\n  id: 0\n  tags: [2 items]\n  … 1 more key (name); use offset=2"
        );
        let (text, _) = call(
            &mut server,
            "outline",
            json!({"file": file.path(), "path": ".users", "limit": 2, "offset": 2, "depth": 1}),
        );
        assert_eq!(
            text,
            "\
.users: [5 items]
  … 2 earlier items ([0]..[1])
  [2]: {3 keys}
  [3]: {3 keys}
  … 1 more item ([4]); use offset=4"
        );

        let (text, _) = call(
            &mut server,
            "outline",
            json!({"file": file.path(), "depth": 3, "limit": 1}),
        );
        assert_eq!(
            text,
            "\
.: {1 key}
  users: [5 items]
    [0]: {3 keys}
      id: 0
      … 2 more keys (tags..name); use path=.users[0] offset=1
    … 4 more items ([1]..[4]); use path=.users offset=1"
        );

        let (text, is_error) = call(
            &mut server,
            "outline",
            json!({"file": file.path(), "path": ".users", "offset": 9}),
        );
        assert!(
            is_error && text.contains("offset 9 is past the end"),
            "{text}"
        );
    }

    #[test]
    fn outline_truncates_long_strings_and_quotes_odd_keys() {
        let file = TempFile::new(
            "outline-strings.json",
            &format!(r#"{{"my key": "{}", "ok": "é\u00e9\n"}}"#, "ab".repeat(50)),
        );
        let mut server = Server::default();
        let (text, _) = call(
            &mut server,
            "outline",
            json!({"file": file.path(), "max_string": 5}),
        );
        assert_eq!(
            text,
            ".: {2 keys}\n  \"my key\": \"ababa…\" (+95 chars)\n  ok: \"é\\u00e9\\n\""
        );
    }

    #[test]
    fn outline_summarises_large_containers_and_multi_doc_files() {
        let file = TempFile::new(
            "outline-multi.json",
            &format!(
                "[{}]\n{{\"a\": 1}}\n",
                (0..400)
                    .map(|i| i.to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        );
        let mut server = Server::default();
        let (text, _) = call(
            &mut server,
            "outline",
            json!({"file": file.path(), "depth": 1}),
        );
        assert_eq!(
            text,
            ".: [2 documents, 2 KB]\n  [0]: [400 items, 2 KB]\n  [1]: {1 key}"
        );
    }

    fn schema_of(file: &TempFile, arguments: Json) -> String {
        let mut arguments = arguments;
        arguments["file"] = json!(file.path());
        let (text, is_error) = call(&mut Server::default(), "schema", arguments);
        assert!(!is_error, "{text}");
        text
    }

    #[test]
    fn schema_merges_records_with_optional_keys_and_mixed_types() {
        let file = TempFile::new(
            "schema-users.json",
            r#"{"users": [
                {"id": 1, "name": "Alice", "email": "a@x.io", "tags": ["admin"], "address": {"city": "Oslo"}},
                {"id": 2, "name": "Bob", "email": null, "nickname": "bo", "tags": [], "address": {"city": "Rome"}},
                {"id": 3, "name": "Cy", "email": "c@x.io", "tags": ["a", "b", "c"], "address": {"city": "Pisa"}}
            ]}"#,
        );
        assert_eq!(
            schema_of(&file, json!({"path": ".users"})),
            "\
.users: array[3]
  []: object
    id: number  e.g. 1
    name: string  e.g. \"Alice\"
    email: string|null (null 1×)  e.g. \"a@x.io\"
    tags: array[0..3]
      []: string  e.g. \"admin\"
    address: object
      city: string  e.g. \"Oslo\"
    nickname?: string (in 1/3)  e.g. \"bo\""
        );
    }

    #[test]
    fn schema_merges_nested_arrays_and_counts_each_type() {
        let file = TempFile::new(
            "schema-nested.json",
            r#"{"orders": [
                {"items": [{"sku": "a", "qty": 1}]},
                {"items": [{"sku": "b"}, {"sku": "c", "qty": 2}]}
            ], "mixed": [1, "a", 2, null], "e": [], "o": {}}"#,
        );
        assert_eq!(
            schema_of(&file, json!({"path": ".orders"})),
            "\
.orders: array[2]
  []: object
    items: array[1..2]
      []: object
        sku: string  e.g. \"a\"
        qty?: number (in 2/3)  e.g. 1"
        );
        assert_eq!(
            schema_of(&file, json!({"path": ".mixed"})),
            ".mixed: array[4]\n  []: number|null|string (null 1×, string 1×)  e.g. 1"
        );
        assert_eq!(
            schema_of(&file, json!({"max_depth": 1})),
            "\
.: object
  orders: array[2]
  mixed: array[4]
  e: array[0]
  o: object"
        );
    }

    #[test]
    fn schema_elides_keys_and_depth() {
        let file = TempFile::new(
            "schema-elide.json",
            r#"{"a": {"b": {"c": [1, 2]}}, "d": 1, "e": 2}"#,
        );
        assert_eq!(
            schema_of(&file, json!({"max_depth": 2, "max_keys": 2})),
            ".: object\n  a: object\n    b: object\n  d: number  e.g. 1\n  … 1 more key"
        );
        assert_eq!(schema_of(&file, json!({"max_depth": 0})), ".: object");
    }

    #[test]
    fn schema_treats_multiple_documents_as_an_array() {
        let file = TempFile::new("schema-docs.json", "{\"a\": 1}\n{\"a\": 2, \"b\": \"x\"}\n");
        assert_eq!(
            schema_of(&file, json!({})),
            ".: array[2]\n  []: object\n    a: number  e.g. 1\n    b?: string (in 1/2)  e.g. \"x\""
        );
    }

    fn search(file: &TempFile, arguments: Json) -> (String, bool) {
        let mut arguments = arguments;
        arguments["file"] = json!(file.path());
        call(&mut Server::default(), "search", arguments)
    }

    const SEARCH_DOC: &str = r#"{"users": [
        {"name": "Alice", "e-mail": "alice@x.io", "note": "say \"hi\"\n"},
        {"name": "Bob", "e-mail": "bob@x.io", "note": null}
    ], "admin": {"name": "alice admin"}, "count": 42, "ok": "ok"}"#;

    #[test]
    fn search_distinguishes_key_and_value_matches() {
        let file = TempFile::new("search-kv.json", SEARCH_DOC);

        let (text, is_error) = search(&file, json!({"query": "alice"}));
        assert!(!is_error);
        assert_eq!(
            text,
            "\
3 matches for \"alice\" in .
.users[0].name: \"Alice\"
.users[0][\"e-mail\"]: \"alice@x.io\"
.admin.name: \"alice admin\""
        );

        let (text, _) = search(&file, json!({"query": "mail", "match": "keys"}));
        assert_eq!(
            text,
            "\
2 matches for \"mail\" in .
.users[0][\"e-mail\"] (key): \"alice@x.io\"
.users[1][\"e-mail\"] (key): \"bob@x.io\""
        );
        let (text, _) = search(&file, json!({"query": "mail", "match": "values"}));
        assert!(text.starts_with("No matches for \"mail\" in . (searched values)"));

        // A row matching on both is listed once.
        let (text, _) = search(&file, json!({"query": "ok"}));
        assert_eq!(text, "1 match for \"ok\" in .\n.ok (key, value): \"ok\"");

        let (text, _) = search(&file, json!({"query": "42"}));
        assert_eq!(text, "1 match for \"42\" in .\n.count: 42");
    }

    #[test]
    fn search_supports_regex_case_and_unescaped_strings() {
        let file = TempFile::new("search-modes.json", SEARCH_DOC);

        let (text, _) = search(&file, json!({"query": "a.ice"}));
        assert!(text.starts_with("No matches"), "{text}");
        let (text, _) = search(&file, json!({"query": "a.ice", "regex": true}));
        assert!(text.starts_with("3 matches"), "{text}");

        let (text, _) = search(&file, json!({"query": "alice", "case_sensitive": true}));
        assert!(text.starts_with("2 matches"), "{text}");
        let (text, _) = search(&file, json!({"query": "Alice", "case_sensitive": true}));
        assert_eq!(
            text,
            "1 match for \"Alice\" in .\n.users[0].name: \"Alice\""
        );

        // Escapes in the file are matched as the characters they stand for.
        let (text, _) = search(&file, json!({"query": "say \"hi\"\n"}));
        assert_eq!(
            text,
            "1 match for \"say \\\"hi\\\"\\n\" in .\n.users[0].note: \"say \\\"hi\\\"\\n\""
        );

        let (text, is_error) = search(&file, json!({"query": "(", "regex": true}));
        assert!(
            is_error && text.starts_with("Invalid regex \"(\""),
            "{text}"
        );
        let (text, is_error) = search(&file, json!({"query": "x", "match": "all"}));
        assert!(is_error && text.contains("`match`"), "{text}");
    }

    #[test]
    fn search_is_limited_to_the_scope() {
        let file = TempFile::new("search-scope.json", SEARCH_DOC);

        let (text, _) = search(&file, json!({"query": "alice", "path": ".admin"}));
        assert_eq!(
            text,
            "1 match for \"alice\" in .admin\n.admin.name: \"alice admin\""
        );
        // The scope's own key is not searched.
        let (text, _) = search(&file, json!({"query": "admin", "path": ".admin"}));
        assert_eq!(
            text,
            "1 match for \"admin\" in .admin\n.admin.name: \"alice admin\""
        );
        let (text, _) = search(&file, json!({"query": "x.io", "path": ".users[1]"}));
        assert_eq!(
            text,
            "1 match for \"x.io\" in .users[1]\n.users[1][\"e-mail\"]: \"bob@x.io\""
        );
        // A primitive scope is searched as itself.
        let (text, _) = search(&file, json!({"query": "4", "path": ".count"}));
        assert_eq!(text, "1 match for \"4\" in .count\n.count: 42");
    }

    #[test]
    fn search_paginates_with_exact_totals() {
        let items: Vec<String> = (0..7).map(|i| format!("\"item{i}\"")).collect();
        let file = TempFile::new("search-page.json", &format!("[{}]", items.join(",")));

        let (text, _) = search(&file, json!({"query": "item", "limit": 3, "offset": 3}));
        assert_eq!(
            text,
            "\
7 matches for \"item\" in . (showing 4..6)
[3]: \"item3\"
[4]: \"item4\"
[5]: \"item5\"
… use offset=6 for more"
        );
        let (text, _) = search(&file, json!({"query": "item", "limit": 3, "offset": 6}));
        assert_eq!(
            text,
            "7 matches for \"item\" in . (showing 7..7)\n[6]: \"item6\""
        );
        let (text, is_error) = search(&file, json!({"query": "item", "offset": 7}));
        assert!(
            is_error && text.contains("offset 7 is past the last match (7 matches"),
            "{text}"
        );
    }

    #[test]
    fn yaml_files_are_parsed_as_yaml_and_cache_follows_changes() {
        let file = TempFile::new("doc.yaml", "name: jless\nitems:\n  - 1\n  - 2\n");
        let mut server = Server::default();
        let (text, _) = call(
            &mut server,
            "get",
            json!({"file": file.path(), "paths": [".items[1]"]}),
        );
        assert_eq!(text, ".items[1] = 2");

        fs::write(&file.0, "name: changed\nitems: []\nextra: true\n").unwrap();
        let (text, _) = call(
            &mut server,
            "get",
            json!({"file": file.path(), "paths": [".name"]}),
        );
        assert_eq!(text, ".name = \"changed\"");
    }

    #[test]
    fn file_errors_are_tool_errors() {
        let bad = TempFile::new("bad.json", "{");
        let mut server = Server::default();
        let (text, is_error) = call(&mut server, "outline", json!({"file": bad.path()}));
        assert!(is_error && text.starts_with("Cannot parse"), "{text}");
        let (text, is_error) = call(
            &mut server,
            "outline",
            json!({"file": "/nonexistent/x.json"}),
        );
        assert!(is_error && text.starts_with("Cannot open"), "{text}");
        let (text, is_error) = call(&mut server, "get", json!({"file": bad.path()}));
        assert!(is_error && text.contains("`paths`"), "{text}");
        let (text, is_error) = call(
            &mut server,
            "outline",
            json!({"file": bad.path(), "depth": "x"}),
        );
        assert!(is_error && text.contains("`depth`"), "{text}");
    }

    #[test]
    fn serves_a_session_over_in_memory_streams() {
        let file = TempFile::new("session.json", r#"{"users": [{"id": 7}]}"#);
        let input = [
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2024-11-05"}}),
            json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
            json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
            json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "get", "arguments": {"file": file.path(), "paths": [".users[0].id"]}}}),
            json!({"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {"name": "nope"}}),
            json!({"jsonrpc": "2.0", "id": 5, "method": "ping"}),
            json!({"jsonrpc": "2.0", "id": 6, "method": "bogus"}),
        ]
        .iter()
        .map(Json::to_string)
        .collect::<Vec<_>>()
        .join("\n")
            + "\n\nnot json\n";

        let mut output = Vec::new();
        run(Cursor::new(input), &mut output).unwrap();
        let responses: Vec<Json> = String::from_utf8(output)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();

        // The notification and blank line produce no response; the bad line gets a parse error.
        assert_eq!(responses.len(), 7);
        assert_eq!(responses[0]["result"]["protocolVersion"], "2024-11-05");
        assert_eq!(responses[0]["result"]["serverInfo"]["name"], "jless");
        let tools = responses[1]["result"]["tools"].as_array().unwrap();
        let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["outline", "get", "schema", "search", "query"]);
        assert!(tools
            .iter()
            .all(|t| t["inputSchema"]["required"][0] == "file"));
        assert_eq!(
            responses[2]["result"],
            json!({"content": [{"type": "text", "text": ".users[0].id = 7"}], "isError": false})
        );
        assert_eq!(responses[3]["error"]["code"], -32602);
        assert_eq!(responses[4]["result"], json!({}));
        assert_eq!(responses[5]["error"]["code"], -32601);
        assert_eq!(responses[5]["id"], 6);
        assert_eq!(responses[6]["error"]["code"], -32700);
    }

    #[test]
    fn unparseable_line_gets_parse_error_with_null_id() {
        let mut output = Vec::new();
        run(Cursor::new("{nope\n"), &mut output).unwrap();
        let response: Json = serde_json::from_slice(&output).unwrap();
        assert_eq!(response["error"]["code"], -32700);
        assert_eq!(response["id"], Json::Null);
    }
}
