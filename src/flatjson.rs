use std::fmt::{Debug, Write};
use std::ops::Range;

use crate::jsonparser;
use crate::lineprinter;
use crate::yamlparser;

#[cfg(feature = "sexp")]
use crate::jsonstringunescaper::{unsafe_unescape_json_string, UnescapeError};

pub type Index = usize;

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum OptionIndex {
    Nil,
    Index(Index),
}

impl OptionIndex {
    pub fn is_nil(&self) -> bool {
        matches!(self, OptionIndex::Nil)
    }

    pub fn is_some(&self) -> bool {
        !self.is_nil()
    }

    pub fn unwrap(&self) -> Index {
        match self {
            OptionIndex::Nil => panic!("Called .unwrap() on Nil OptionIndex"),
            OptionIndex::Index(i) => *i,
        }
    }
}

pub const NIL: usize = usize::MAX;

impl From<usize> for OptionIndex {
    fn from(i: usize) -> Self {
        if i == NIL {
            OptionIndex::Nil
        } else {
            OptionIndex::Index(i)
        }
    }
}

#[derive(PartialEq, Copy, Clone)]
pub enum PathType {
    Dot,
    Bracket,
    Query,
    // Just used for the status bar.
    DotWithTopLevelIndex,
}

#[derive(Debug)]
pub struct FlatJson(
    pub Vec<Row>,
    // Single-line pretty printed version of the JSON.
    // Rows will contain references into this.
    pub String,
    // Max nesting depth.
    pub usize,
);

impl FlatJson {
    pub fn last_visible_index(&self) -> Index {
        let last_index = self.0.len() - 1;

        let row = &self.0[last_index];

        if row.is_container() && row.is_collapsed() {
            row.pair_index().unwrap()
        } else {
            last_index
        }
    }

    pub fn last_visible_item(&self) -> Index {
        let mut last_index = self.0.len() - 1;

        loop {
            let row = &self.0[last_index];

            if row.is_primitive() {
                return last_index;
            }

            if row.is_closing_of_container() && row.is_collapsed() {
                return row.pair_index().unwrap();
            }

            last_index -= 1;
        }
    }

    pub fn prev_visible_row(&self, index: Index) -> OptionIndex {
        if index == 0 {
            return OptionIndex::Nil;
        }

        let row = &self.0[index - 1];

        if row.is_closing_of_container() && row.is_collapsed() {
            row.pair_index()
        } else {
            OptionIndex::Index(index - 1)
        }
    }

    pub fn next_visible_row(&self, mut index: Index) -> OptionIndex {
        // If row is collapsed container, jump to closing char and move past there.
        if self.0[index].is_opening_of_container() && self.0[index].is_collapsed() {
            index = self.0[index].pair_index().unwrap();
        }

        // We can always go to the next row, unless we're at the end of the file.
        if index == self.0.len() - 1 {
            return OptionIndex::Nil;
        }

        OptionIndex::Index(index + 1)
    }

    pub fn prev_item(&self, mut index: Index) -> OptionIndex {
        while let OptionIndex::Index(i) = self.prev_visible_row(index) {
            if !self.0[i].is_closing_of_container() {
                return OptionIndex::Index(i);
            }

            index = i;
        }

        OptionIndex::Nil
    }

    pub fn next_item(&self, mut index: Index) -> OptionIndex {
        while let OptionIndex::Index(i) = self.next_visible_row(index) {
            if !self.0[i].is_closing_of_container() {
                return OptionIndex::Index(i);
            }

            index = i;
        }

        OptionIndex::Nil
    }

    pub fn expand(&mut self, index: Index) {
        if let OptionIndex::Index(pair) = self.0[index].pair_index() {
            self.0[pair].expand();
        }
        self.0[index].expand();
    }

    pub fn collapse(&mut self, index: Index) {
        if let OptionIndex::Index(pair) = self.0[index].pair_index() {
            self.0[pair].collapse();
        }
        self.0[index].collapse();
    }

    pub fn toggle_collapsed(&mut self, index: Index) {
        if let OptionIndex::Index(pair) = self.0[index].pair_index() {
            self.0[pair].toggle_collapsed();
        }
        self.0[index].toggle_collapsed();
    }

    pub fn first_visible_ancestor(&self, mut index: Index) -> Index {
        let mut visible_ancestor = index;
        while let OptionIndex::Index(parent) = self[index].parent {
            if self[parent].is_collapsed() {
                visible_ancestor = parent;
            }
            index = parent;
        }
        visible_ancestor
    }

    pub fn build_path_to_node(&self, path_type: PathType, index: Index) -> Result<String, String> {
        let mut buf = String::new();

        // Some special handling for top-level elements.
        if self[index].parent.is_nil() {
            match path_type {
                PathType::Dot | PathType::Bracket => {
                    return Err("Cannot build path to top-level element".to_string());
                }
                PathType::Query => {
                    return Ok(".".to_string());
                }
                PathType::DotWithTopLevelIndex => { /* Handled in impl */ }
            }
        }

        self.build_path_to_node_impl(path_type, index, &mut buf)?;
        Ok(buf)
    }

    pub fn find_index_by_path(&self, path: &str) -> Option<Index> {
        if path == "input" {
            return match self.0.first() {
                Some(row) if !row.is_closing_of_container() => Some(0),
                _ => None,
            };
        }

        let suffix = path.strip_prefix("input").unwrap_or(path);

        for (index, row) in self.0.iter().enumerate() {
            if row.is_closing_of_container() {
                continue;
            }

            match self.build_path_to_node(PathType::DotWithTopLevelIndex, index) {
                Ok(canonical_path) if canonical_path == suffix => return Some(index),
                _ => {}
            }
        }

        None
    }

    fn build_path_to_node_impl(
        &self,
        path_type: PathType,
        index: Index,
        buf: &mut String,
    ) -> Result<(), String> {
        let row = &self[index];

        if row.is_closing_of_container() {
            return self.build_path_to_node_impl(path_type, row.pair_index().unwrap(), buf);
        }

        if let OptionIndex::Index(parent_index) = row.parent {
            self.build_path_to_node_impl(path_type, parent_index, buf)?;
        }

        let res = if let Some(key_range) = &row.key_range {
            let key_open_delimiter = &self.1[key_range.start..key_range.start + 1];
            let key = &self.1[key_range.start + 1..key_range.end - 1];

            // For non-string keys in YAML.
            if key_open_delimiter == "[" {
                if path_type == PathType::Query {
                    return Err(
                        "Path to node contains non-string keys not supported in JSON".to_string(),
                    );
                }

                write!(buf, "[{key}]")
            } else {
                if path_type != PathType::Bracket && lineprinter::js_identifier().is_match(key) {
                    write!(buf, ".{key}")
                } else {
                    if path_type == PathType::Query && row.depth == 1 {
                        // Handle square brackets as the first part of the path.
                        write!(buf, ".[\"{key}\"]")
                    } else {
                        write!(buf, "[\"{key}\"]")
                    }
                }
            }
        } else {
            if row.parent.is_nil() {
                // We only print the top level index for this PathType,
                // but we don't print it out if there's only a single
                // top-level element.
                if path_type == PathType::DotWithTopLevelIndex
                    && (index != 0 || row.next_sibling.is_some())
                {
                    write!(buf, "[{}]", row.index_in_parent)
                } else {
                    Ok(())
                }
            } else {
                match path_type {
                    PathType::Query => {
                        if row.depth == 1 {
                            // Handle square brackets as the first part of the path.
                            write!(buf, ".[]")
                        } else {
                            write!(buf, "[]")
                        }
                    }
                    _ => write!(buf, "[{}]", row.index_in_parent),
                }
            }
        };

        res.map_err(|e| e.to_string())
    }

    pub fn pretty_printed(&self) -> String {
        let mut buf = String::new();

        for row in self.0.iter() {
            for _ in 0..row.depth {
                buf.push_str("  ");
            }
            if let Some(ref key_range) = row.key_range {
                buf.push_str(&self.1[key_range.clone()]);
                buf.push_str(": ");
            }
            let mut trailing_comma = row.parent.is_some() && row.next_sibling.is_some();
            if let Some(container_type) = row.value.container_type() {
                if row.value.is_opening_of_container() {
                    buf.push_str(container_type.open_str());
                    // Don't print trailing commas after { or [.
                    trailing_comma = false;
                } else {
                    buf.push_str(container_type.close_str());
                    // Check container opening to see if we have a next sibling.
                    trailing_comma = row.parent.is_some()
                        && self[row.pair_index().unwrap()].next_sibling.is_some();
                }
            } else {
                buf.push_str(&self.1[row.range.clone()]);
            }
            if trailing_comma {
                buf.push(',');
            }
            buf.push('\n');
        }

        buf
    }

    #[cfg(feature = "sexp")]
    fn sexp_atom_needs_escaping(s: &str) -> bool {
        // See: https://github.com/janestreet/sexplib0/blob/master/src/sexp.ml#L58
        if s.len() == 0 {
            return true;
        }

        let bytes = s.as_bytes();
        let last_ch_index = bytes.len() - 1;
        for (i, ch) in bytes.iter().enumerate() {
            match ch {
                // sexp syntactical characters must be escaped
                b' ' | b'"' | b'(' | b')' | b';' | b'\\' => return true,
                // The start or end of a multiline comment "#| comment |#" must be escaped
                b'|' => {
                    if i < last_ch_index && bytes[i + 1] == b'#' {
                        return true;
                    }
                }
                b'#' => {
                    if i < last_ch_index && bytes[i + 1] == b'|' {
                        return true;
                    }
                }
                // sexplib0 source matches [0 .. 32]. 32 is space, and I included
                // that above more explicitly.
                0..=31 | 127..=255 => return true,
                _ => (),
            }
        }

        false
    }

    #[cfg(feature = "sexp")]
    fn escape_and_write_sexp_atom(buf: &mut String, atom: &str) {
        // https://github.com/janestreet/sexplib0/blob/master/src/sexp.ml#L81-L132
        buf.push('"');
        for ch in atom.bytes() {
            match ch {
                // Double quote and backslashes are escaped
                b'"' => buf.push_str(r#"\""#),
                b'\\' => buf.push_str(r#"\\"#),
                // White space get special escape codes
                b'\n' => buf.push_str(r#"\n"#),
                b'\t' => buf.push_str(r#"\t"#),
                b'\r' => buf.push_str(r#"\r"#),
                8 /* backspace */ => buf.push_str(r#"\b"#),
                32..=126 => buf.push(ch as char),
                _ => {
                    buf.push('\\');
                    let zero = b'0';
                    buf.push((zero + (ch / 100)) as char);
                    buf.push((zero + ((ch / 10) % 10)) as char);
                    buf.push((zero + (ch % 10)) as char);
                }
            }
        }
        buf.push('"');
    }

    #[cfg(feature = "sexp")]
    fn write_sexp_atom(&self, buf: &mut String, range: Range<usize>) -> Result<(), UnescapeError> {
        let quoteless_range = (range.start + 1)..(range.end - 1);
        let string_value = &self.1[quoteless_range];

        match unsafe_unescape_json_string(string_value) {
            Ok(unescaped) => {
                if Self::sexp_atom_needs_escaping(&unescaped) {
                    Self::escape_and_write_sexp_atom(buf, &unescaped);
                } else {
                    buf.push_str(&unescaped);
                }
                Ok(())
            }
            Err(err) => Err(err),
        }
    }

    #[cfg(feature = "sexp")]
    pub fn sexp_string(&self) -> Result<String, UnescapeError> {
        let mut buf = String::new();

        for row in self.0.iter() {
            // Write a space between elements
            if row.parent.is_some() && row.prev_sibling.is_some() {
                buf.push(' ');
            }

            // Write start of key-value tuple
            if let Some(ref key_range) = row.key_range {
                buf.push('(');
                self.write_sexp_atom(&mut buf, key_range.clone())?;
                buf.push(' ');
            }

            match &row.value {
                Value::Null | Value::EmptyObject | Value::EmptyArray => buf.push_str("()"),
                Value::Boolean | Value::Number => buf.push_str(&self.1[row.range.clone()]),
                Value::String => self.write_sexp_atom(&mut buf, row.range.clone())?,
                Value::OpenContainer { .. } => buf.push('('),
                Value::CloseContainer { .. } => buf.push(')'),
            }

            // Close key-value tuple if we wrote a primitive. If we wrote the closing of a
            // container, check if the opening had a key, and close it.
            if row.is_primitive() && row.key_range.is_some() {
                buf.push(')');
            } else if row.is_closing_of_container() {
                let opening_of_container_row = &self.0[row.pair_index().unwrap()];
                if opening_of_container_row.key_range.is_some() {
                    buf.push(')');
                }
            }

            // Write newline after every top-level sexp.
            if row.value.is_closing_of_container() && row.parent.is_nil() {
                buf.push('\n');
            }
        }

        Ok(buf)
    }

    // A lot of the code here is almost identical to pretty_printed, but
    // there are some subtle enough differences, and the code isn't that
    // complicated, that I don't think it's worth it to try to have them
    // share an implementation.
    pub fn pretty_printed_value(&self, value_index: Index) -> Result<String, std::fmt::Error> {
        if self[value_index].is_primitive() {
            return Ok(self.1[self[value_index].range.clone()].to_string());
        }

        let mut buf = String::new();

        let container_type = self[value_index].value.container_type().unwrap();
        let depth_offset = self[value_index].depth;
        let pair_index = self[value_index].pair_index().unwrap();

        let start_index = value_index.min(pair_index);
        let end_index = value_index.max(pair_index);

        writeln!(buf, "{}", container_type.open_str())?;

        for index in start_index + 1..end_index {
            let row = &self[index];
            for _ in 0..(row.depth - depth_offset) {
                write!(buf, "  ")?;
            }
            if let Some(ref key_range) = row.key_range {
                write!(buf, "{}: ", &self.1[key_range.clone()])?;
            }
            let mut trailing_comma = row.parent.is_some() && row.next_sibling.is_some();
            if let Some(container_type) = row.value.container_type() {
                if row.value.is_opening_of_container() {
                    write!(buf, "{}", container_type.open_str())?;
                    // Don't print trailing commas after { or [.
                    trailing_comma = false;
                } else {
                    write!(buf, "{}", container_type.close_str())?;
                    // Check container opening to see if we have a next sibling.
                    trailing_comma = row.parent.is_some()
                        && self[row.pair_index().unwrap()].next_sibling.is_some();
                }
            } else {
                write!(buf, "{}", &self.1[row.range.clone()])?;
            }
            if trailing_comma {
                write!(buf, ",")?;
            }
            writeln!(buf)?;
        }

        writeln!(buf, "{}", container_type.close_str())?;

        Ok(buf)
    }
}

impl std::ops::Index<usize> for FlatJson {
    type Output = Row;

    fn index(&self, index: usize) -> &Self::Output {
        &self.0[index]
    }
}

impl std::ops::IndexMut<usize> for FlatJson {
    fn index_mut(&mut self, index: usize) -> &mut Self::Output {
        &mut self.0[index]
    }
}

#[derive(Debug)]
pub struct Row {
    pub parent: OptionIndex,
    // Should these also be set on the CloseContainers?
    pub prev_sibling: OptionIndex,
    pub next_sibling: OptionIndex,

    pub depth: usize,
    pub index_in_parent: usize,
    pub range: Range<usize>,
    pub key_range: Option<Range<usize>>,
    pub value: Value,
}

impl Row {
    pub fn is_primitive(&self) -> bool {
        self.value.is_primitive()
    }
    pub fn is_container(&self) -> bool {
        self.value.is_container()
    }
    pub fn is_string(&self) -> bool {
        self.value.is_string()
    }
    pub fn is_opening_of_container(&self) -> bool {
        self.value.is_opening_of_container()
    }
    pub fn is_closing_of_container(&self) -> bool {
        self.value.is_closing_of_container()
    }
    pub fn is_collapsed(&self) -> bool {
        self.value.is_collapsed()
    }
    pub fn is_expanded(&self) -> bool {
        self.value.is_expanded()
    }
    pub fn is_array(&self) -> bool {
        self.value.is_array()
    }

    fn expand(&mut self) {
        self.value.expand()
    }
    fn collapse(&mut self) {
        self.value.collapse()
    }
    fn toggle_collapsed(&mut self) {
        self.value.toggle_collapsed()
    }

    pub fn first_child(&self) -> OptionIndex {
        self.value.first_child()
    }
    pub fn last_child(&self) -> OptionIndex {
        self.value.last_child()
    }
    pub fn pair_index(&self) -> OptionIndex {
        self.value.pair_index()
    }

    // The range of what the row represents on the screen. If the row is
    // a container, and it is collapsed, this includes the entire range
    // of the container, but if it is expanded, it just represents the
    // single opening character.
    //
    // This also includes the key range for objects.
    pub fn range_represented_by_row(&self) -> Range<usize> {
        let start = match &self.key_range {
            Some(key_range) => key_range.start,
            None => self.range.start,
        };

        let end = if self.is_container() && self.is_expanded() {
            self.range.start + 1
        } else {
            self.range.end
        };

        start..end
    }
}

#[derive(Copy, Clone, Debug)]
pub enum ContainerType {
    Object,
    Array,
}

impl ContainerType {
    pub fn open_str(&self) -> &'static str {
        match self {
            ContainerType::Object => "{",
            ContainerType::Array => "[",
        }
    }

    pub fn close_str(&self) -> &'static str {
        match self {
            ContainerType::Object => "}",
            ContainerType::Array => "]",
        }
    }

    pub fn collapsed_preview(&self) -> &'static str {
        match self {
            ContainerType::Object => "{…}",
            ContainerType::Array => "[…]",
        }
    }
}

#[derive(Debug)]
pub enum Value {
    Null,
    Boolean,
    Number,
    String,
    EmptyObject,
    EmptyArray,
    OpenContainer {
        container_type: ContainerType,
        collapsed: bool,
        first_child: Index,
        close_index: Index,
    },
    CloseContainer {
        container_type: ContainerType,
        collapsed: bool,
        last_child: Index,
        open_index: Index,
    },
}

impl Value {
    pub fn is_primitive(&self) -> bool {
        !self.is_container()
    }

    pub fn is_container(&self) -> bool {
        matches!(
            self,
            Value::OpenContainer { .. } | Value::CloseContainer { .. }
        )
    }

    pub fn is_string(&self) -> bool {
        matches!(self, Value::String)
    }

    pub fn container_type(&self) -> Option<ContainerType> {
        match self {
            Value::OpenContainer { container_type, .. } => Some(*container_type),
            Value::CloseContainer { container_type, .. } => Some(*container_type),
            _ => None,
        }
    }

    pub fn is_opening_of_container(&self) -> bool {
        matches!(self, Value::OpenContainer { .. })
    }

    pub fn is_closing_of_container(&self) -> bool {
        matches!(self, Value::CloseContainer { .. })
    }

    pub fn is_collapsed(&self) -> bool {
        match self {
            Value::OpenContainer { collapsed, .. } => *collapsed,
            Value::CloseContainer { collapsed, .. } => *collapsed,
            _ => false,
        }
    }

    pub fn is_expanded(&self) -> bool {
        !self.is_collapsed()
    }

    pub fn is_array(&self) -> bool {
        matches!(
            self,
            Value::OpenContainer {
                container_type: ContainerType::Array,
                ..
            } | Value::CloseContainer {
                container_type: ContainerType::Array,
                ..
            }
        )
    }

    fn toggle_collapsed(&mut self) {
        self.set_collapsed(!self.is_collapsed())
    }

    fn expand(&mut self) {
        self.set_collapsed(false)
    }

    fn collapse(&mut self) {
        self.set_collapsed(true)
    }

    fn set_collapsed(&mut self, val: bool) {
        match self {
            Value::OpenContainer {
                ref mut collapsed, ..
            } => *collapsed = val,
            Value::CloseContainer {
                ref mut collapsed, ..
            } => *collapsed = val,
            _ => {}
        }
    }

    fn first_child(&self) -> OptionIndex {
        match self {
            Value::OpenContainer { first_child, .. } => OptionIndex::Index(*first_child),
            _ => OptionIndex::Nil,
        }
    }

    fn last_child(&self) -> OptionIndex {
        match self {
            Value::CloseContainer { last_child, .. } => OptionIndex::Index(*last_child),
            _ => OptionIndex::Nil,
        }
    }

    fn pair_index(&self) -> OptionIndex {
        match self {
            Value::OpenContainer { close_index, .. } => OptionIndex::Index(*close_index),
            Value::CloseContainer { open_index, .. } => OptionIndex::Index(*open_index),
            _ => OptionIndex::Nil,
        }
    }
}

pub fn parse_top_level_json(json: String) -> Result<FlatJson, String> {
    let (rows, pretty, depth) = jsonparser::parse(&json)?;
    Ok(FlatJson(rows, pretty, depth))
}

pub fn parse_top_level_yaml(yaml: String) -> Result<FlatJson, String> {
    let (rows, pretty, depth) = yamlparser::parse(yaml)?;
    Ok(FlatJson(rows, pretty, depth))
}

pub type ParseResult = (Vec<Row>, String, usize);

impl FlatJson {
    // If the row at `index` is a string whose unescaped contents are valid
    // JSON, parse the contents and replace the row in place with the parsed
    // tree, keeping the same key (for object values) and re-linking the tree
    // so that all indices, sibling links, container links, and byte ranges
    // remain consistent. Returns the index of the new root of the spliced
    // tree.
    //
    // The parse function is passed in so that the JSON or YAML parser can be
    // used, depending on the data format of the document.
    pub fn decode_focused_string(
        &mut self,
        index: Index,
        parse: fn(&str) -> Result<ParseResult, String>,
    ) -> Result<Index, String> {
        let row = &self[index];
        if !row.is_string() {
            return Err("Current value is not a string".to_string());
        }

        let range = row.range.clone();
        if range.len() < 2 {
            return Err("Current value is not a valid string".to_string());
        }

        // The range includes the quotes, so we skip them to get the string contents.
        let string_value = &self.1[(range.start + 1)..(range.end - 1)];

        let unescaped = crate::jsonstringunescaper::safe_unescape_json_string(string_value)
            .map_err(|err| format!("{err}"))?;

        let (sub_rows, sub_pretty, sub_depth) = parse(&unescaped)?;
        if sub_rows.is_empty() || sub_rows[0].next_sibling.is_some() {
            return Err("Decoded value must contain exactly one top-level value".to_string());
        }

        let old_range_start = range.start;
        let old_len = range.len();

        let parent = self[index].parent;
        let prev_sibling = self[index].prev_sibling;
        let next_sibling = self[index].next_sibling;
        let depth = self[index].depth;
        let index_in_parent = self[index].index_in_parent;
        let key_range = self[index].key_range.clone();

        // Rebase the parsed subtree rows onto the position of the old string
        // row. The parsed subtree is a fresh arena starting at index 0, and we
        // place it at indices `index..=index+delta` in this tree, so every
        // subtree-local index is shifted by `index` exactly once. The first
        // row of the subtree takes over the old row's parent, sibling links,
        // depth, index_in_parent, and key.
        let delta = sub_rows.len() - 1;
        let base = index;
        let mut new_sub_rows: Vec<Row> = Vec::with_capacity(sub_rows.len());
        for mut sub_row in sub_rows {
            sub_row.parent = match sub_row.parent {
                OptionIndex::Index(p) => OptionIndex::Index(p + base),
                OptionIndex::Nil => OptionIndex::Nil,
            };
            sub_row.prev_sibling = match sub_row.prev_sibling {
                OptionIndex::Index(p) => OptionIndex::Index(p + base),
                OptionIndex::Nil => OptionIndex::Nil,
            };
            sub_row.next_sibling = match sub_row.next_sibling {
                OptionIndex::Index(p) => OptionIndex::Index(p + base),
                OptionIndex::Nil => OptionIndex::Nil,
            };
            sub_row.depth += depth;

            // Shift the byte ranges: the parsed subtree's pretty-printed text
            // is placed starting at the old string's position in the buffer.
            sub_row.range.start += old_range_start;
            sub_row.range.end += old_range_start;
            if let Some(key_range) = &mut sub_row.key_range {
                key_range.start += old_range_start;
                key_range.end += old_range_start;
            }

            match &mut sub_row.value {
                Value::OpenContainer {
                    first_child,
                    close_index,
                    ..
                } => {
                    *first_child += base;
                    *close_index += base;
                }
                Value::CloseContainer {
                    last_child,
                    open_index,
                    ..
                } => {
                    *last_child += base;
                    *open_index += base;
                }
                _ => {}
            }

            new_sub_rows.push(sub_row);
        }
        // The subtree root keeps the old string row's identity: its parent,
        // sibling links, index within the parent, and key. Its following
        // sibling moved because the splice adds rows before it.
        {
            let root = &mut new_sub_rows[0];
            root.parent = parent;
            root.prev_sibling = prev_sibling;
            root.next_sibling = shift_option_index(next_sibling, index, delta);
            root.index_in_parent = index_in_parent;
            root.key_range = key_range;
        }

        let root_index = index;
        let last_new_index = index + delta;

        // Replace the single string row with the parsed subtree.
        self.0.splice(index..=index, new_sub_rows);

        // Now shift all pre-existing indices that point past the splice
        // point. Rows before the splice point may still reference rows after
        // it (e.g. a container's close_index), so we walk the whole tree.
        // Do not touch the newly spliced rows: their local links were rebased
        // above, and shifting them again corrupts nested containers.
        for (i, row) in self.0.iter_mut().enumerate() {
            let in_subtree = i >= index && i <= last_new_index;
            if in_subtree {
                continue;
            }
            row.parent = shift_option_index(row.parent, index, delta);
            row.prev_sibling = shift_option_index(row.prev_sibling, index, delta);
            row.next_sibling = shift_option_index(row.next_sibling, index, delta);
            match &mut row.value {
                Value::OpenContainer {
                    first_child,
                    close_index,
                    ..
                } => {
                    *first_child = shift_index(*first_child, index, delta);
                    *close_index = shift_index(*close_index, index, delta);
                }
                Value::CloseContainer {
                    last_child,
                    open_index,
                    ..
                } => {
                    *last_child = shift_index(*last_child, index, delta);
                    *open_index = shift_index(*open_index, index, delta);
                }
                _ => {}
            }
        }

        // Indices equal to `index` intentionally remain unchanged: they now
        // identify the new subtree root. This preserves the parser's sibling
        // semantics, where siblings always point to a value's root/opening
        // row rather than its closing row.

        // Shift ranges for text after the splice and extend ranges that span
        // it. In particular, ancestor container ranges begin before the
        // decoded string but end after it.
        let bytes_delta = sub_pretty.len() as isize - old_len as isize;
        if bytes_delta != 0 {
            let old_range_end = old_range_start + old_len;
            for (i, row) in self.0.iter_mut().enumerate() {
                if i >= index && i <= last_new_index {
                    continue;
                }

                if row.range.start >= old_range_end {
                    shift_range(&mut row.range, bytes_delta);
                } else if row.range.end >= old_range_end {
                    shift_range_end(&mut row.range, bytes_delta);
                }
                if let Some(key_range) = &mut row.key_range {
                    if key_range.start >= old_range_end {
                        shift_range(key_range, bytes_delta);
                    } else if key_range.end >= old_range_end {
                        shift_range_end(key_range, bytes_delta);
                    }
                }
            }
        }

        // Splice the parsed text into the buffer at the old string's position.
        self.1.replace_range(range, &sub_pretty);

        // Update max depth.
        self.2 = self.2.max(depth + sub_depth);

        Ok(root_index)
    }
}

fn shift_option_index(index: OptionIndex, pivot: usize, delta: usize) -> OptionIndex {
    match index {
        OptionIndex::Index(i) if i > pivot => OptionIndex::Index(i + delta),
        other => other,
    }
}

fn shift_index(index: usize, pivot: usize, delta: usize) -> usize {
    if index > pivot {
        index + delta
    } else {
        index
    }
}

fn shift_range(range: &mut Range<usize>, delta: isize) {
    if delta >= 0 {
        range.start += delta as usize;
        range.end += delta as usize;
    } else {
        range.start -= (-delta) as usize;
        range.end -= (-delta) as usize;
    }
}

fn shift_range_end(range: &mut Range<usize>, delta: isize) {
    if delta >= 0 {
        range.end += delta as usize;
    } else {
        range.end -= (-delta) as usize;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OBJECT: &str = r#"{
        "1": 1,
        "2": [
            3,
            "4"
        ],
        "6": {
            "7": null,
            "8": true,
            "9": 9
        },
        "11": 11
    }"#;

    const NESTED_OBJECT: &str = r#"[
        {
            "2": [
                3
            ],
            "5": {
                "6": 6
            }
        }
    ]"#;

    #[test]
    fn test_flatten_json() {
        let fj = parse_top_level_json(OBJECT.to_owned()).unwrap();

        assert_flat_json_fields(
            "parent",
            &fj,
            vec![NIL, 0, 0, 2, 2, 0, 0, 6, 6, 6, 0, 0, NIL],
            |elem| elem.parent,
        );

        assert_flat_json_fields(
            "prev_sibling",
            &fj,
            vec![NIL, NIL, 1, NIL, 3, NIL, 2, NIL, 7, 8, NIL, 6, NIL],
            |elem| elem.prev_sibling,
        );

        assert_flat_json_fields(
            "next_sibling",
            &fj,
            vec![NIL, 2, 6, 4, NIL, NIL, 11, 8, 9, NIL, NIL, NIL, NIL],
            |elem| elem.next_sibling,
        );

        assert_flat_json_fields(
            "first_child",
            &fj,
            vec![1, NIL, 3, NIL, NIL, NIL, 7, NIL, NIL, NIL, NIL, NIL, NIL],
            |elem| elem.first_child(),
        );

        assert_flat_json_fields(
            "last_child",
            &fj,
            vec![NIL, NIL, NIL, NIL, NIL, 4, NIL, NIL, NIL, NIL, 9, NIL, 11],
            |elem| elem.last_child(),
        );

        assert_flat_json_fields(
            "{open,close}_index",
            &fj,
            vec![12, NIL, 5, NIL, NIL, 2, 10, NIL, NIL, NIL, 6, NIL, 0],
            |elem| elem.pair_index(),
        );

        assert_flat_json_fields(
            "depth",
            &fj,
            vec![0, 1, 1, 2, 2, 1, 1, 2, 2, 2, 1, 1, 0],
            |elem| OptionIndex::Index(elem.depth),
        );
    }

    fn assert_flat_json_fields<T: Into<OptionIndex> + Debug + Copy>(
        field: &'static str,
        fj: &FlatJson,
        field_values: Vec<T>,
        accessor_fn: fn(&Row) -> OptionIndex,
    ) {
        assert_eq!(
            fj.0.len(),
            field_values.len(),
            "length of flat json and field_values don't match",
        );

        for (i, (elem, expected_value)) in fj.0.iter().zip(field_values.iter()).enumerate() {
            assert_eq!(
                accessor_fn(elem),
                Into::<OptionIndex>::into(*expected_value),
                "incorrect {field} at index {i}",
            );
        }
    }

    #[test]
    fn test_first_visible_ancestor() {
        let mut fj = parse_top_level_json(NESTED_OBJECT.to_owned()).unwrap();
        assert_eq!(fj.first_visible_ancestor(3), 3);
        assert_eq!(fj.first_visible_ancestor(6), 6);
        fj.collapse(5);
        assert_eq!(fj.first_visible_ancestor(6), 5);
        assert_eq!(fj.first_visible_ancestor(5), 5);
        fj.collapse(1);
        assert_eq!(fj.first_visible_ancestor(6), 1);
        fj.expand(5);
        assert_eq!(fj.first_visible_ancestor(6), 1);
        fj.collapse(0);
        assert_eq!(fj.first_visible_ancestor(6), 0);
    }

    #[test]
    fn test_move_by_visible_rows_simple() {
        let fj = parse_top_level_json(OBJECT.to_owned()).unwrap();

        assert_visited_rows(&fj, vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, NIL]);
    }

    #[test]
    fn test_move_by_visible_rows_collapsed() {
        let mut fj = parse_top_level_json(NESTED_OBJECT.to_owned()).unwrap();

        fj.collapse(2);
        assert_visited_rows(&fj, vec![1, 2, 5, 6, 7, 8, 9, NIL]);

        fj.collapse(5);
        assert_visited_rows(&fj, vec![1, 2, 5, 8, 9, NIL]);

        fj.collapse(1);
        assert_visited_rows(&fj, vec![1, 9, NIL]);

        fj.collapse(0);
        assert_visited_rows(&fj, vec![NIL]);
    }

    #[test]
    fn test_move_by_items_simple() {
        let fj = parse_top_level_json(OBJECT.to_owned()).unwrap();
        assert_visited_items(&fj, vec![1, 2, 3, 4, 6, 7, 8, 9, 11, NIL]);

        let fj = parse_top_level_json(NESTED_OBJECT.to_owned()).unwrap();
        assert_visited_items(&fj, vec![1, 2, 3, 5, 6, NIL]);
    }

    #[test]
    fn test_move_by_items_collapsed() {
        let mut fj = parse_top_level_json(NESTED_OBJECT.to_owned()).unwrap();

        fj.collapse(2);
        assert_visited_items(&fj, vec![1, 2, 5, 6, NIL]);

        fj.collapse(5);
        assert_visited_items(&fj, vec![1, 2, 5, NIL]);

        fj.expand(2);
        assert_visited_items(&fj, vec![1, 2, 3, 5, NIL]);

        fj.collapse(1);
        assert_visited_items(&fj, vec![1, NIL]);

        fj.collapse(0);
        assert_visited_items(&fj, vec![NIL]);
    }

    fn assert_row_iter(
        movement_name: &'static str,
        fj: &FlatJson,
        start_index: Index,
        expected_visited_rows: &Vec<usize>,
        movement_fn: fn(&FlatJson, Index) -> OptionIndex,
    ) {
        let mut curr_index = start_index;
        for expected_index in expected_visited_rows.iter() {
            let next_index = movement_fn(fj, curr_index).to_usize();

            assert_eq!(
                next_index,
                *expected_index,
                "expected {}({}) to be {:?}",
                movement_name,
                curr_index,
                OptionIndex::from(*expected_index),
            );

            curr_index = next_index;
        }
    }

    fn assert_visited_rows(fj: &FlatJson, mut expected: Vec<usize>) {
        assert_next_visited_rows(fj, 0, &expected);
        let mut start = 0;
        if expected.len() > 1 {
            // Want to turn: 0; [1, 2, 3, 4, NIL]
            // into:         4; [3, 2, 1, 0, NIL]
            start = expected[expected.len() - 2];
            expected.pop();
            expected.pop();
            expected.reverse();
            expected.push(0);
            expected.push(NIL);
        }
        assert_prev_visited_rows(fj, start, &expected);
    }

    fn assert_next_visited_rows(fj: &FlatJson, start_index: Index, expected: &Vec<usize>) {
        assert_row_iter(
            "next_visible_row",
            fj,
            start_index,
            expected,
            FlatJson::next_visible_row,
        );
    }

    fn assert_prev_visited_rows(fj: &FlatJson, start_index: Index, expected: &Vec<usize>) {
        assert_row_iter(
            "prev_visible_row",
            fj,
            start_index,
            expected,
            FlatJson::prev_visible_row,
        );
    }

    fn assert_visited_items(fj: &FlatJson, mut expected: Vec<usize>) {
        assert_next_visited_items(fj, 0, &expected);
        let mut start = 0;
        if expected.len() > 1 {
            // Want to turn: 0; [1, 2, 3, 4, NIL]
            // into:         4; [3, 2, 1, 0, NIL]
            start = expected[expected.len() - 2];
            expected.pop();
            expected.pop();
            expected.reverse();
            expected.push(0);
            expected.push(NIL);
        }
        assert_prev_visited_items(fj, start, &expected);
    }

    fn assert_next_visited_items(fj: &FlatJson, start_index: Index, expected: &Vec<usize>) {
        assert_row_iter("next_item", fj, start_index, expected, FlatJson::next_item);
    }

    fn assert_prev_visited_items(fj: &FlatJson, start_index: Index, expected: &Vec<usize>) {
        assert_row_iter("prev_item", fj, start_index, expected, FlatJson::prev_item);
    }

    #[test]
    fn test_root_object_build_path_to_node() {
        use PathType::*;

        const ROOT_OBJECT: &str = r#"{
            "non js key": 1,
            "plain_key": [
                {},
                {
                    "nested": 5,
                },
            ],
        }"#;

        let fj = parse_top_level_json(ROOT_OBJECT.to_owned()).unwrap();

        assert!(fj.build_path_to_node(Dot, 0).is_err());
        assert!(fj.build_path_to_node(Bracket, 0).is_err());
        assert_eq!(".", fj.build_path_to_node(Query, 0).unwrap());
        assert_eq!("", fj.build_path_to_node(DotWithTopLevelIndex, 0).unwrap());

        let path = r#"["non js key"]"#;
        let paths = (path, path, r#".["non js key"]"#, path);
        assert_paths_to_node(&fj, 1, paths);

        let nested_paths = (
            ".plain_key[1].nested",
            r#"["plain_key"][1]["nested"]"#,
            ".plain_key[].nested",
            ".plain_key[1].nested",
        );
        assert_paths_to_node(&fj, 5, nested_paths);
    }

    #[test]
    fn test_root_array_build_path_to_node() {
        use PathType::*;

        const ROOT_ARRAY: &str = r#"[
            1,
            {
                "nested": {
                    "more nested": 4,
                },
            },
        ]"#;

        let fj = parse_top_level_json(ROOT_ARRAY.to_owned()).unwrap();

        assert!(fj.build_path_to_node(Dot, 0).is_err());
        assert!(fj.build_path_to_node(Bracket, 0).is_err());
        assert_eq!(".", fj.build_path_to_node(Query, 0).unwrap());
        assert_eq!("", fj.build_path_to_node(DotWithTopLevelIndex, 0).unwrap());

        let paths = ("[0]", "[0]", ".[]", "[0]");
        assert_paths_to_node(&fj, 1, paths);

        let nested_paths = (
            r#"[1].nested["more nested"]"#,
            r#"[1]["nested"]["more nested"]"#,
            r#".[].nested["more nested"]"#,
            r#"[1].nested["more nested"]"#,
        );
        assert_paths_to_node(&fj, 4, nested_paths);
    }

    #[test]
    fn test_multi_top_level_build_path_to_node() {
        use PathType::*;

        const MULTI_TOP_LEVEL: &str = r#"[
            {
                "nested": [
                    3,
                ],
            },
        ]
        {
            "plain_key": [
                {
                    "nested": 10,
                },
            ],
        }"#;

        let fj = parse_top_level_json(MULTI_TOP_LEVEL.to_owned()).unwrap();

        assert!(fj.build_path_to_node(Dot, 0).is_err());
        assert!(fj.build_path_to_node(Bracket, 0).is_err());
        assert_eq!(".", fj.build_path_to_node(Query, 0).unwrap());
        assert_eq!(
            "[0]",
            fj.build_path_to_node(DotWithTopLevelIndex, 0).unwrap()
        );

        assert!(fj.build_path_to_node(Dot, 7).is_err());
        assert!(fj.build_path_to_node(Bracket, 7).is_err());
        assert_eq!(".", fj.build_path_to_node(Query, 7).unwrap());
        assert_eq!(
            "[1]",
            fj.build_path_to_node(DotWithTopLevelIndex, 7).unwrap()
        );

        let paths = (
            "[0].nested[0]",
            r#"[0]["nested"][0]"#,
            ".[].nested[]",
            "[0][0].nested[0]",
        );
        assert_paths_to_node(&fj, 3, paths);

        let paths = (
            ".plain_key[0].nested",
            r#"["plain_key"][0]["nested"]"#,
            ".plain_key[].nested",
            "[1].plain_key[0].nested",
        );
        assert_paths_to_node(&fj, 10, paths);
    }

    #[test]
    fn test_build_path_to_node_yaml_non_string_key() {
        use PathType::*;

        const YAML: &str = r#"{
            [1, 1]: 1,
        }"#;
        let fj = parse_top_level_yaml(YAML.to_owned()).unwrap();
        assert_eq!("[[1, 1]]", fj.build_path_to_node(Dot, 1).unwrap());
        assert_eq!("[[1, 1]]", fj.build_path_to_node(Bracket, 1).unwrap());
        assert!(fj.build_path_to_node(Query, 1).is_err());
    }

    #[test]
    fn test_find_index_by_path_uses_canonical_paths() {
        let fj = parse_top_level_json(
            r#"{
                "users": [{"email address": "a@example.com"}],
                "punctuation!": 2
            }
            {"users": [3]}"#
                .to_owned(),
        )
        .unwrap();

        assert_eq!(fj.find_index_by_path("input"), Some(0));
        assert_eq!(fj.find_index_by_path("input[0].users"), Some(1));
        assert_eq!(
            fj.find_index_by_path("input[0].users[0][\"email address\"]"),
            Some(3)
        );
        assert_eq!(
            fj.find_index_by_path("[0].users[0][\"email address\"]"),
            Some(3)
        );
        assert_eq!(fj.find_index_by_path("input[1].users[0]"), Some(10));
        assert_eq!(fj.find_index_by_path("input[0][\"punctuation!\"]"), Some(6));
        assert_eq!(fj.find_index_by_path("input.punctuation!"), None);

        let single_root = parse_top_level_json("{\"value\": 1}".to_owned()).unwrap();
        assert_eq!(single_root.find_index_by_path("input"), Some(0));
        assert_eq!(single_root.find_index_by_path(""), Some(0));

        let root_array = parse_top_level_json("[{\"value\": 1}]".to_owned()).unwrap();
        assert_eq!(root_array.find_index_by_path("input"), Some(0));
        assert_eq!(root_array.find_index_by_path("input[0]"), Some(1));
        assert_eq!(root_array.find_index_by_path("[0].value"), Some(2));

        let yaml = parse_top_level_yaml("{1: one}".to_owned()).unwrap();
        assert_eq!(yaml.find_index_by_path("input[1]"), Some(1));
        assert_eq!(yaml.find_index_by_path("[1]"), Some(1));
    }

    #[track_caller]
    fn assert_paths_to_node(fj: &FlatJson, index: Index, paths: (&str, &str, &str, &str)) {
        use PathType::*;

        let dot = fj.build_path_to_node(Dot, index).unwrap();
        let bracket = fj.build_path_to_node(Bracket, index).unwrap();
        let query = fj.build_path_to_node(Query, index).unwrap();
        let dot_top_level = fj.build_path_to_node(DotWithTopLevelIndex, index).unwrap();

        assert_eq!(
            paths,
            (
                dot.as_str(),
                bracket.as_str(),
                query.as_str(),
                dot_top_level.as_str()
            )
        );
    }

    #[test]
    fn test_pretty_print() {
        const JSON: &str = r#"{"a":1,"b":[2,{},[],false],"c":null}
            [ "d"   , [1,{      "e" :   7 }]   ]"#;
        const PRETTY: &str = r#"{
  "a": 1,
  "b": [
    2,
    {},
    [],
    false
  ],
  "c": null
}
[
  "d",
  [
    1,
    {
      "e": 7
    }
  ]
]
"#;
        let fj = parse_top_level_json(JSON.to_owned()).unwrap();
        assert_eq!(PRETTY, fj.pretty_printed());
    }

    #[test]
    #[cfg(feature = "sexp")]
    fn test_sexp_string() {
        const JSON: &str = r#"{"a":1,"b":[2,{},[],false],"c":null}
            [ "d"   , [1,{      "e" :   7 }]   ]"#;
        const PRETTY: &str = r#"((a 1) (b (2 () () false)) (c ()))
(d (1 ((e 7))))
"#;
        let fj = parse_top_level_json(JSON.to_owned()).unwrap();
        assert_eq!(PRETTY, fj.sexp_string().unwrap());
    }

    #[test]
    #[cfg(feature = "sexp")]
    fn test_sexp_string_escaping() {
        const JSON: &str = r#"["", "a b", "a\"b", "a\\b", "a#|b", "a|#b", "a;b", {"a(b": "a)b"}]
            ["\n\t\r\b", "\u0000\u001f\u007f"]"#;
        const PRETTY: &str = r#"("" "a b" "a\"b" "a\\b" "a#|b" "a|#b" "a;b" (("a(b" "a)b")))
("\n\t\r\b" "\000\031\127")
"#;
        let fj = parse_top_level_json(JSON.to_owned()).unwrap();
        assert_eq!(PRETTY, fj.sexp_string().unwrap());
    }

    #[test]
    fn test_pretty_printed_value() {
        const JSON: &str = r#"[[{"3":3,"4":[5, 6, {"8": false}]}]]"#;
        let fj = parse_top_level_json(JSON.to_owned()).unwrap();
        const PRETTY_INNER_OBJ: &str = r#"{
  "3": 3,
  "4": [
    5,
    6,
    {
      "8": false
    }
  ]
}
"#;
        assert_eq!(PRETTY_INNER_OBJ, fj.pretty_printed_value(2).unwrap());
        assert_eq!("3", fj.pretty_printed_value(3).unwrap());

        const PRETTY_ARRAY: &str = r#"[
  5,
  6,
  {
    "8": false
  }
]
"#;
        assert_eq!(PRETTY_ARRAY, fj.pretty_printed_value(4).unwrap());
        assert_eq!("6", fj.pretty_printed_value(6).unwrap());

        const PRETTY_NESTED_OBJ: &str = "{\n  \"8\": false\n}\n";
        assert_eq!(PRETTY_NESTED_OBJ, fj.pretty_printed_value(7).unwrap());
    }

    #[test]
    fn test_decode_focused_string_object_value() {
        //    0                 16
        let mut fj =
            parse_top_level_json(r#"{"sub-data": "{\"foo\": \"bar\"}"}"#.to_owned()).unwrap();

        // The string is at index 1.
        assert!(fj[1].is_string());
        assert_eq!(fj[1].key_range, Some(2..12)); // "sub-data"

        let new_index = fj.decode_focused_string(1, jsonparser::parse).unwrap();
        assert_eq!(new_index, 1);

        // The decoded value is an object under the same key.
        assert!(fj[1].is_opening_of_container());
        assert_eq!(fj[1].key_range, Some(2..12));
        assert_eq!(fj[1].parent, OptionIndex::Index(0));
        assert_eq!(fj[1].index_in_parent, 0);
        assert_eq!(fj[1].first_child(), OptionIndex::Index(2));

        // "foo": "bar" is the only member.
        assert_eq!(fj[2].key_range, Some(16..21)); // "foo"
        assert_eq!(fj[2].range, 23..28); // "bar"
        assert!(fj[2].is_string());

        // The object closes at the right place.
        assert_eq!(fj[1].pair_index(), OptionIndex::Index(3));
        assert!(matches!(
            fj[3].value,
            Value::CloseContainer {
                container_type: ContainerType::Object,
                ..
            }
        ));

        // The tree still round-trips to the same structure.
        let path = fj
            .build_path_to_node(crate::flatjson::PathType::Bracket, 2)
            .unwrap();
        assert_eq!(path, r#"["sub-data"]["foo"]"#);

        // Navigation still works.
        assert_visited_rows(&fj, vec![1, 2, 3, 4, NIL]);
    }

    #[test]
    fn test_decode_focused_string_scalar() {
        let mut fj = parse_top_level_json(r#"{"a": "42"}"#.to_owned()).unwrap();
        assert!(fj[1].is_string());

        let new_index = fj.decode_focused_string(1, jsonparser::parse).unwrap();
        assert_eq!(new_index, 1);
        assert!(matches!(fj[1].value, Value::Number));
        assert_eq!(&fj.1[fj[1].range.clone()], "42");
        assert_eq!(fj[1].key_range, Some(2..5)); // "a"
    }

    #[test]
    fn test_decode_focused_string_not_a_string() {
        let mut fj = parse_top_level_json(r#"{"a": 42}"#.to_owned()).unwrap();
        assert!(matches!(fj[1].value, Value::Number));

        let err = fj.decode_focused_string(1, jsonparser::parse).unwrap_err();
        assert_eq!(err, "Current value is not a string");
    }

    #[test]
    fn test_decode_focused_string_invalid_json() {
        let mut fj = parse_top_level_json(r#"{"a": "hello"}"#.to_owned()).unwrap();
        assert!(fj[1].is_string());

        let err = fj.decode_focused_string(1, jsonparser::parse).unwrap_err();
        assert!(
            err.contains("Unexpected"),
            "expected a parse error, got: {err}"
        );
    }

    #[test]
    fn test_decode_focused_string_twice() {
        // The decoded value is itself a JSON string that contains JSON.
        let mut fj = parse_top_level_json(r#"{"a": "{\"b\": \"[1, 2]\"}"}"#.to_owned()).unwrap();

        // First decode turns the outer string into an object.
        fj.decode_focused_string(1, jsonparser::parse).unwrap();
        assert!(fj[1].is_opening_of_container());
        assert!(fj[2].is_string()); // "b": "[1, 2]"

        // Second decode turns the inner string into an array.
        fj.decode_focused_string(2, jsonparser::parse).unwrap();
        assert!(fj[2].is_opening_of_container());
        assert_eq!(fj[2].first_child(), OptionIndex::Index(3));
        assert!(matches!(fj[3].value, Value::Number));
        assert_eq!(&fj.1[fj[3].range.clone()], "1");
        assert!(matches!(fj[4].value, Value::Number));
        assert_eq!(&fj.1[fj[4].range.clone()], "2");
    }

    #[test]
    fn test_decode_focused_string_empty_container() {
        // Decode a string that is the only child of an array into an empty object.
        let mut fj = parse_top_level_json(r#"[ "{}" ]"#.to_owned()).unwrap();
        // 0=open-arr 1=string 2=close-arr
        assert!(fj[1].is_string());

        fj.decode_focused_string(1, jsonparser::parse).unwrap();
        // The string becomes an empty object: 0=open-arr 1=empty-obj 2=close-arr
        assert!(matches!(fj[1].value, Value::EmptyObject));
        assert_eq!(fj[0].first_child(), OptionIndex::Index(1));
        assert_eq!(fj[2].last_child(), OptionIndex::Index(1));
        assert_eq!(fj[0].pair_index(), OptionIndex::Index(2));
    }

    #[test]
    fn test_decode_focused_string_top_level() {
        // A top-level string that decodes to a number.
        let mut fj = parse_top_level_json(r#""42""#.to_owned()).unwrap();
        // 0=string
        assert!(fj[0].is_string());

        fj.decode_focused_string(0, jsonparser::parse).unwrap();
        assert!(matches!(fj[0].value, Value::Number));
        assert_eq!(fj.0.len(), 1);
        assert_eq!(&fj.1[fj[0].range.clone()], "42");
    }

    #[test]
    fn test_decode_focused_string_first_last_sibling() {
        // {"a": "1", "b": "[2, 3]", "c": "4"}
        //  0=open 1="a":"1" 2="b":"[2, 3]" 3="c":"4" 4=close
        let mut fj =
            parse_top_level_json(r#"{"a": "1", "b": "[2, 3]", "c": "4"}"#.to_owned()).unwrap();

        // Decode the middle value ("b").
        fj.decode_focused_string(2, jsonparser::parse).unwrap();
        assert!(fj[2].is_opening_of_container());
        // Sibling links are preserved.
        assert_eq!(fj[1].next_sibling, OptionIndex::Index(2));
        assert_eq!(fj[2].next_sibling, OptionIndex::Index(6)); // "c"
        assert_eq!(fj[6].prev_sibling, OptionIndex::Index(2)); // "c" prev is decoded root
                                                               // "a" and "c" still point to their own values.
        assert_eq!(fj[1].key_range, Some(2..5)); // "a"
        assert_eq!(fj[6].key_range, Some(25..28)); // "c"

        // Decode the first value ("a").
        fj.decode_focused_string(1, jsonparser::parse).unwrap();
        assert!(matches!(fj[1].value, Value::Number));
        assert_eq!(fj[0].first_child(), OptionIndex::Index(1));

        // Decode the last value ("c").
        fj.decode_focused_string(6, jsonparser::parse).unwrap();
        assert!(matches!(fj[6].value, Value::Number));
        assert_eq!(fj[7].last_child(), OptionIndex::Index(6)); // object close's last is "c"
    }

    #[test]
    fn test_decode_focused_string_rebases_nested_container_links_once() {
        let mut fj = parse_top_level_json(
            r#"{"before": 0, "decoded": "{\"nested\": [1, 2], \"tail\": 3}", "after": 4}"#
                .to_owned(),
        )
        .unwrap();

        fj.decode_focused_string(2, jsonparser::parse).unwrap();

        // The inserted object has an array child and a following primitive.
        // These links are subtree-local, so a second rebase would take them
        // out of bounds.
        assert_eq!(fj[2].first_child(), OptionIndex::Index(3));
        assert_eq!(fj[2].pair_index(), OptionIndex::Index(8));
        assert_eq!(fj[3].parent, OptionIndex::Index(2));
        assert_eq!(fj[3].first_child(), OptionIndex::Index(4));
        assert_eq!(fj[3].pair_index(), OptionIndex::Index(6));
        assert_eq!(fj[4].next_sibling, OptionIndex::Index(5));
        assert_eq!(fj[5].prev_sibling, OptionIndex::Index(4));
        assert_eq!(fj[3].next_sibling, OptionIndex::Index(7));
        assert_eq!(fj[7].prev_sibling, OptionIndex::Index(3));

        // Outer siblings refer to the decoded value's root, not its closing
        // row, which makes collapsed-value traversal skip the whole subtree.
        assert_eq!(fj[2].next_sibling, OptionIndex::Index(9));
        assert_eq!(fj[9].prev_sibling, OptionIndex::Index(2));
        fj.collapse(2);
        assert_eq!(fj.next_visible_row(2), OptionIndex::Index(9));
        assert_eq!(
            fj.pretty_printed_value(2).unwrap(),
            "{\n  \"nested\": [\n    1,\n    2\n  ],\n  \"tail\": 3\n}\n"
        );
    }

    #[test]
    fn test_decode_focused_string_updates_ancestor_ranges() {
        let mut fj = parse_top_level_json(r#"[{"target": "[1, 2]"}]"#.to_owned()).unwrap();

        fj.decode_focused_string(2, jsonparser::parse).unwrap();

        assert_eq!(&fj.1[fj[0].range.clone()], r#"[{ "target": [1, 2] }]"#);
        assert_eq!(&fj.1[fj[1].range.clone()], r#"{ "target": [1, 2] }"#);
        assert_eq!(fj[0].range.end, fj.1.len());
        assert_eq!(fj[1].range.end, fj.1.len() - 1);
    }

    #[test]
    fn test_decode_focused_string_rejects_multiple_top_level_values_without_mutating() {
        let mut fj = parse_top_level_json(r#"{"target": "1\n2"}"#.to_owned()).unwrap();
        let rows_before = format!("{:?}", fj.0);
        let pretty_before = fj.1.clone();
        let depth_before = fj.2;

        let err = fj.decode_focused_string(1, jsonparser::parse).unwrap_err();

        assert_eq!(
            err,
            "Decoded value must contain exactly one top-level value"
        );
        assert_eq!(format!("{:?}", fj.0), rows_before);
        assert_eq!(fj.1, pretty_before);
        assert_eq!(fj.2, depth_before);
    }
}
