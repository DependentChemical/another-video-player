//! Universal schema-driven rendering of `settings.json`.
//!
//! The bundled `settings.json` is the schema *and* the set of defaults. A
//! sibling `value` key holds the user's choice for a control; `null` or a
//! missing `value` means "use `default`". Every leaf carries a `type`, a
//! `display-name`, a `description`, `default` and `value`, so the settings
//! modal renders itself from the file and new controls are added by adding
//! entries, not code.
//!
//! Container objects render as groups. A container that carries `spawnable`
//! (with an `id-value` template under it) renders every existing
//! `main-list` entry and offers adding new entries; entries are cloned from
//! `spawnable/id-value`. Raw scalar leaves (a plain string, number or
//! boolean without a `value`/`default` wrapper) render with an inferred
//! type so existing per-site fields keep working.

use serde_json::{Map, Value};

/// The bundled `settings.json`, the schema and the set of defaults.
pub fn bundled_settings_json() -> &'static str {
    crate::BUILTIN
}

/// Sets `value` at `pointer` in an in-memory document.
pub fn set_value_in_document(
    document: &mut Value,
    pointer: &str,
    value: Value,
) -> Result<(), crate::Error> {
    set_pointer(document, pointer, value).map_err(crate::Error::Invalid)
}

/// Sets `value` at `pointer` in `path`, writing back a pretty-printed
/// document. A missing file is seeded from `schema_json`; an unparsable
/// existing file is an error, never silently replaced.
pub fn set_value_in_file(
    path: impl AsRef<std::path::Path>,
    schema_json: &str,
    pointer: &str,
    value: Value,
) -> Result<(), crate::Error> {
    let path = path.as_ref();
    let mut document = read_or_seed(path, schema_json)?;
    set_value_in_document(&mut document, pointer, value)?;
    write_document_atomic(path, &document)
}

/// Adds a new entry to an in-memory `main-list`, cloning the container's
/// `spawnable/id-value` template. Returns the new key.
pub fn add_spawnable_entry_in_document(
    document: &mut Value,
    schema_json: &str,
    list_pointer: &str,
    key_prefix: &str,
) -> Result<String, crate::Error> {
    let container_pointer = list_pointer.strip_suffix("/main-list").unwrap_or(list_pointer);
    let template_pointer = join_pointer(&join_pointer(container_pointer, "spawnable"), "id-value");
    let schema = parse_document(schema_json).unwrap_or_else(|| Value::Object(Map::new()));
    let rendered_user = serde_json::to_string(document).unwrap_or_else(|_| "{}".to_string());
    let rendered_rows = render_form(schema_json, Some(rendered_user.as_str()));
    let template = rendered_rows
        .iter()
        .find(|row| row.kind == SettingsRowKind::Spawnable.as_str() && row.id == list_pointer)
        .map(|row| row.spawnable_template.clone())
        .or_else(|| get_pointer(&schema, &template_pointer).cloned())
        .unwrap_or_else(|| Value::Object(Map::new()));
    let mut template = materialize_spawnable_template(template);

    let existing_keys: Vec<String> = get_pointer(document, list_pointer)
        .and_then(Value::as_object)
        .map(|map| map.keys().cloned().collect())
        .unwrap_or_default();
    let mut key = key_prefix.to_string();
    let mut counter = 1;
    while existing_keys.iter().any(|existing| existing.eq_ignore_ascii_case(&key)) {
        counter += 1;
        key = format!("{key_prefix}{counter}");
    }

    let template_is_leaf = template.as_object().is_some_and(|obj| leaf_type(obj).is_some());
    if !template_is_leaf
        && let Some(obj) = template.as_object_mut()
        && obj.contains_key("display-name")
    {
        match obj.get_mut("display-name") {
            Some(Value::Object(fields)) => {
                fields.insert("value".to_string(), Value::String(key.clone()));
            }
            Some(slot @ Value::String(_)) => *slot = Value::String(key.clone()),
            Some(Value::Null) | None => {
                obj.insert("display-name".to_string(), Value::String(key.clone()));
            }
            _ => {}
        }
    }

    let entry_pointer = join_pointer(list_pointer, &key);
    set_value_in_document(document, &entry_pointer, template)?;
    Ok(key)
}

/// Adds a new entry to the `main-list` at `list_pointer`, cloning the
/// `spawnable/id-value` template of the container. Returns the new key.
pub fn add_spawnable_entry_in_file(
    path: impl AsRef<std::path::Path>,
    schema_json: &str,
    list_pointer: &str,
    key_prefix: &str,
) -> Result<String, crate::Error> {
    let path = path.as_ref();
    let mut document = read_or_seed(path, schema_json)?;
    let key =
        add_spawnable_entry_in_document(&mut document, schema_json, list_pointer, key_prefix)?;
    write_document_atomic(path, &document)?;
    Ok(key)
}

/// Converts canonical per-field `spawnable` schemas into the actual shape
/// an existing per-site entry uses. Raw template fields are cloned.
fn materialize_spawnable_template(template: Value) -> Value {
    let Some(obj) = template.as_object() else { return template };
    if leaf_type(obj).is_some() {
        return template;
    }
    let mut out = Map::new();
    for (field, field_template) in obj {
        match field.as_str() {
            "display-name" | "regex" if field_template.is_object() => {
                let value = field_template
                    .get("value")
                    .and_then(Value::as_str)
                    .filter(|value| !value.is_empty())
                    .or_else(|| field_template.get("default").and_then(Value::as_str))
                    .unwrap_or_default();
                out.insert(field.clone(), Value::String(value.to_string()));
            }
            _ => {
                out.insert(field.clone(), field_template.clone());
            }
        }
    }
    Value::Object(out)
}

/// Removes the entry `key` from an in-memory `main-list`, returning whether
/// anything was removed.
pub fn remove_spawnable_entry_in_document(
    document: &mut Value,
    list_pointer: &str,
    key: &str,
) -> bool {
    remove_pointer_key(document, list_pointer, key)
}

/// Removes the entry `key` from the `main-list` at `list_pointer`. A
/// missing file or entry renders this a no-op; an unparsable existing file
/// is an error.
pub fn remove_spawnable_entry_in_file(
    path: impl AsRef<std::path::Path>,
    schema_json: &str,
    list_pointer: &str,
    key: &str,
) -> Result<(), crate::Error> {
    let path = path.as_ref();
    if !path.is_file() {
        return Ok(());
    }
    let mut document = read_or_seed(path, schema_json)?;
    remove_spawnable_entry_in_document(&mut document, list_pointer, key);
    write_document_atomic(path, &document)
}

/// Writes a complete settings document atomically.
pub fn save_document(
    path: impl AsRef<std::path::Path>,
    document: &Value,
) -> Result<(), crate::Error> {
    write_document_atomic(path.as_ref(), document)
}

fn read_or_seed(path: &std::path::Path, schema_json: &str) -> Result<Value, crate::Error> {
    match std::fs::read_to_string(path) {
        Ok(content) => {
            let stripped = content.strip_prefix('\u{feff}').unwrap_or(&content);
            serde_json::from_str(stripped)
                .map_err(|error| crate::Error::Invalid(format!("{}: {error}", path.display())))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let stripped = schema_json.strip_prefix('\u{feff}').unwrap_or(schema_json);
            serde_json::from_str(stripped).map_err(|error| crate::Error::Invalid(error.to_string()))
        }
        Err(error) => Err(crate::Error::Invalid(format!("{}: {error}", path.display()))),
    }
}

fn write_document_atomic(path: &std::path::Path, document: &Value) -> Result<(), crate::Error> {
    let rendered = serde_json::to_string_pretty(document)
        .map_err(|error| crate::Error::Invalid(error.to_string()))?;
    let rendered = rendered + "\n";
    if let Some(parent) = path.parent().filter(|parent| !parent.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)
            .map_err(|error| crate::Error::Invalid(error.to_string()))?;
    }
    let file_name = path.file_name().and_then(|name| name.to_str()).unwrap_or("settings.json");
    let temp = match path.parent().filter(|parent| !parent.as_os_str().is_empty()) {
        Some(parent) => parent.join(format!(".{file_name}.tmp-{}", std::process::id())),
        None => std::path::PathBuf::from(format!(".{file_name}.tmp-{}", std::process::id())),
    };
    if let Err(error) = std::fs::write(&temp, rendered) {
        let _ = std::fs::remove_file(&temp);
        return Err(crate::Error::Invalid(error.to_string()));
    }
    match std::fs::rename(&temp, path) {
        Ok(()) => Ok(()),
        Err(error) => {
            let _ = std::fs::remove_file(&temp);
            Err(crate::Error::Invalid(error.to_string()))
        }
    }
}

/// The kind of control a [`SettingsRow`] renders as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsRowKind {
    /// A top-level section heading.
    Section,
    /// A nested group heading.
    Group,
    /// A boolean toggle.
    Boolean,
    /// An integer with optional minimum and maximum.
    Integer,
    /// A free-form string.
    String,
    /// A choice from a fixed list of `options`.
    Select,
    /// A spawnable container: existing `main-list` entries plus an add action.
    Spawnable,
    /// One named entry inside a spawnable `main-list`.
    Entry,
}

impl SettingsRowKind {
    /// The stable name handed to the interface.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Section => "section",
            Self::Group => "group",
            Self::Boolean => "boolean",
            Self::Integer => "integer",
            Self::String => "string",
            Self::Select => "select",
            Self::Spawnable => "spawnable",
            Self::Entry => "entry",
        }
    }
}

/// One rendered row of the settings form.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SettingsRow {
    /// JSON pointer to the value location edited by this row, or to the
    /// container for heading, spawnable and entry rows.
    pub id: String,
    /// Which control renders, as [`SettingsRowKind::as_str`] returns.
    pub kind: String,
    /// Human-readable label.
    pub display_name: String,
    /// Optional explanation shown under the label.
    pub description: String,
    /// Nesting depth for indentation.
    pub depth: u32,
    /// Current boolean value.
    pub value_bool: bool,
    /// Current integer value.
    pub value_int: i64,
    /// Current string value.
    pub value_string: String,
    /// Whether [`SettingsRow::minimum`] applies.
    pub has_minimum: bool,
    /// Inclusive lower bound for integers.
    pub minimum: i64,
    /// Whether [`SettingsRow::maximum`] applies.
    pub has_maximum: bool,
    /// Inclusive upper bound for integers.
    pub maximum: i64,
    /// Allowed values for select controls.
    pub options: Vec<String>,
    /// Whether an entry can be removed.
    pub removable: bool,
    /// Whether a spawnable container accepts new entries.
    pub can_add: bool,
    /// `spawnable/id-value` template for new entries, for spawnable rows.
    pub spawnable_template: Value,
    /// Key inside the `main-list`, for entry rows.
    pub key: String,
    /// JSON pointer to the `main-list`, for spawnable and entry rows.
    pub container_path: String,
}

/// An in-memory editing session over one `settings.json` document.
///
/// Schema comes from the bundled `settings.json`. `original_document` is
/// the on-disk state at opening (or seeded bundled contents when no user
/// file exists); `draft_document` holds unsaved edits. Nothing reaches
/// disk until [`SettingsEditor::save_to_file`] succeeds.
#[derive(Debug, Clone)]
pub struct SettingsEditor {
    schema_json: String,
    original_document: Value,
    draft_document: Value,
}

impl SettingsEditor {
    /// Opens `path`, seeded from `schema_json` when no file exists. An
    /// unparsable existing file is an error and is never replaced.
    pub fn open(
        schema_json: &str,
        path: impl AsRef<std::path::Path>,
    ) -> Result<Self, crate::Error> {
        let original_document = read_or_seed(path.as_ref(), schema_json)?;
        Ok(Self {
            schema_json: schema_json.to_string(),
            original_document: original_document.clone(),
            draft_document: original_document,
        })
    }

    /// Opens an editing session over an already-loaded document.
    pub fn new(schema_json: &str, document: Value) -> Self {
        Self {
            schema_json: schema_json.to_string(),
            original_document: document.clone(),
            draft_document: document,
        }
    }

    /// Rendered rows for the current draft.
    pub fn rows(&self) -> Vec<SettingsRow> {
        let rendered_user =
            serde_json::to_string(&self.draft_document).unwrap_or_else(|_| "{}".to_string());
        render_form(&self.schema_json, Some(rendered_user.as_str()))
    }

    /// Whether the draft differs from the saved original.
    pub fn is_dirty(&self) -> bool {
        self.original_document != self.draft_document
    }

    /// The current draft document.
    pub fn draft_document(&self) -> &Value {
        &self.draft_document
    }

    /// The saved original document.
    pub fn original_document(&self) -> &Value {
        &self.original_document
    }

    /// Sets one generated value location in the draft.
    pub fn set_value(&mut self, pointer: &str, value: Value) -> Result<(), crate::Error> {
        set_value_in_document(&mut self.draft_document, pointer, value)
    }

    /// Adds one spawnable entry in the draft. Returns the generated key.
    pub fn add_spawnable_entry(
        &mut self,
        list_pointer: &str,
        key_prefix: &str,
    ) -> Result<String, crate::Error> {
        add_spawnable_entry_in_document(
            &mut self.draft_document,
            &self.schema_json,
            list_pointer,
            key_prefix,
        )
    }

    /// Removes one spawnable entry in the draft.
    pub fn remove_spawnable_entry(&mut self, list_pointer: &str, key: &str) -> bool {
        remove_spawnable_entry_in_document(&mut self.draft_document, list_pointer, key)
    }

    /// Discards all unsaved edits, restoring the original document.
    pub fn discard(&mut self) {
        self.draft_document = self.original_document.clone();
    }

    /// Saves the current draft atomically and makes it the new original.
    pub fn save_to_file(&mut self, path: impl AsRef<std::path::Path>) -> Result<(), crate::Error> {
        let path = path.as_ref();
        write_document_atomic(path, &self.draft_document)?;
        self.original_document = self.draft_document.clone();
        Ok(())
    }

    /// Marks an already-written draft as saved.
    pub fn mark_saved(&mut self) {
        self.original_document = self.draft_document.clone();
    }
}

/// Keys that carry schema metadata rather than nested settings.
const METADATA_KEYS: &[&str] = &[
    "display-name",
    "description",
    "type",
    "minimum",
    "maximum",
    "options",
    "default",
    "value",
    "spawnable",
    "id-value",
];

/// The type value of a canonical leaf.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LeafType {
    Boolean,
    Integer,
    String,
    Select,
}

impl LeafType {
    fn kind(self) -> SettingsRowKind {
        match self {
            Self::Boolean => SettingsRowKind::Boolean,
            Self::Integer => SettingsRowKind::Integer,
            Self::String => SettingsRowKind::String,
            Self::Select => SettingsRowKind::Select,
        }
    }
}

/// Renders `schema_json` (the bundled document) merged with `user_json`
/// (the user's `settings.json`, when it exists) into flat form rows.
///
/// Layout comes from `schema_json`; current values come from `user_json`
/// first, then from `value`, then from `default`. Content that cannot be
/// parsed is ignored; the bundled document then renders on its own.
pub fn render_form(schema_json: &str, user_json: Option<&str>) -> Vec<SettingsRow> {
    let schema = parse_document(schema_json).unwrap_or_else(|| Value::Object(Map::new()));
    let value = user_json.and_then(parse_document);
    let mut rows = Vec::new();
    let Some(root) = schema.as_object() else { return rows };
    for (key, child) in root {
        if METADATA_KEYS.contains(&key.as_str()) {
            continue;
        }
        let pointer = join_pointer("", key);
        let child_value = value.as_ref().and_then(|value| value.get(key));
        render_at(key, child, child_value, &pointer, 0, &mut rows);
    }
    rows
}

/// Parses one JSON document, tolerating a UTF-8 byte-order mark.
pub fn parse_document(json: &str) -> Option<Value> {
    let json = json.strip_prefix('\u{feff}').unwrap_or(json);
    serde_json::from_str(json).ok()
}

fn render_at(
    key: &str,
    schema_node: &Value,
    value_node: Option<&Value>,
    pointer: &str,
    depth: u32,
    rows: &mut Vec<SettingsRow>,
) {
    let label = label_of(key, schema_node);
    let description = description_of(schema_node);

    match schema_node {
        Value::Object(obj) => {
            if let Some(leaf_type) = leaf_type(obj) {
                render_control(
                    schema_node,
                    value_node,
                    pointer,
                    depth,
                    rows,
                    leaf_type,
                    label,
                    description,
                );
            } else if obj.contains_key("spawnable") {
                render_spawnable(schema_node, value_node, pointer, depth, rows, label, description);
            } else {
                rows.push(SettingsRow {
                    id: pointer.to_string(),
                    kind: (if depth == 0 {
                        SettingsRowKind::Section
                    } else {
                        SettingsRowKind::Group
                    })
                    .as_str()
                    .to_string(),
                    display_name: label,
                    description,
                    depth,
                    ..SettingsRow::default()
                });
                render_object_children(schema_node, value_node, pointer, depth + 1, rows);
            }
        }
        Value::Bool(_) => render_raw(
            SettingsRowKind::Boolean,
            schema_node,
            value_node,
            pointer,
            depth,
            rows,
            label,
        ),
        Value::Number(number) if number.is_i64() || number.is_u64() => {
            render_raw(
                SettingsRowKind::Integer,
                schema_node,
                value_node,
                pointer,
                depth,
                rows,
                label,
            );
        }
        Value::Number(_) | Value::String(_) => {
            render_raw(
                SettingsRowKind::String,
                schema_node,
                value_node,
                pointer,
                depth,
                rows,
                label,
            );
        }
        _ => {}
    }
}

fn render_object_children(
    schema_node: &Value,
    value_node: Option<&Value>,
    pointer: &str,
    depth: u32,
    rows: &mut Vec<SettingsRow>,
) {
    let Some(obj) = schema_node.as_object() else { return };
    let mut rendered: Vec<String> = Vec::new();
    let in_spawnable = obj.contains_key("spawnable");
    for (key, child) in obj {
        if METADATA_KEYS.contains(&key.as_str()) || key == "spawnable" {
            continue;
        }
        if key == "main-list" && in_spawnable {
            rendered.push(key.clone());
            continue; // rendered by `render_spawnable`
        }
        let child_pointer = join_pointer(pointer, key);
        let child_value = value_node.and_then(|value| value.get(key));
        render_at(key, child, child_value, &child_pointer, depth, rows);
        rendered.push(key.clone());
    }
    // Render keys that only exist on the user side when missing from the
    // bundled schema (e.g. extra per-site entries added at runtime).
    if let Some(user_obj) = value_node.and_then(Value::as_object) {
        for (key, child_value) in user_obj {
            if rendered.iter().any(|done| done == key)
                || METADATA_KEYS.contains(&key.as_str())
                || key == "spawnable"
                || key == "id-value"
            {
                continue;
            }
            let child_pointer = join_pointer(pointer, key);
            render_at(key, child_value, Some(child_value), &child_pointer, depth, rows);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn render_control(
    schema_node: &Value,
    value_node: Option<&Value>,
    pointer: &str,
    depth: u32,
    rows: &mut Vec<SettingsRow>,
    leaf_type: LeafType,
    label: String,
    description: String,
) {
    let kind = leaf_type.kind();
    let effective = effective_value(schema_node, value_node);
    let mut row = SettingsRow {
        id: join_pointer(pointer, "value"),
        kind: kind.as_str().to_string(),
        display_name: label,
        description,
        depth,
        ..SettingsRow::default()
    };
    match kind {
        SettingsRowKind::Boolean => {
            row.value_bool = effective.and_then(Value::as_bool).unwrap_or(false)
        }
        SettingsRowKind::Integer => {
            row.value_int = effective.and_then(as_i64).unwrap_or(0);
            if let Some(minimum) = schema_node.get("minimum").and_then(as_i64) {
                row.has_minimum = true;
                row.minimum = minimum;
            }
            if let Some(maximum) = schema_node.get("maximum").and_then(as_i64) {
                row.has_maximum = true;
                row.maximum = maximum;
            }
        }
        SettingsRowKind::String => {
            row.value_string = effective.and_then(Value::as_str).unwrap_or_default().to_string();
        }
        SettingsRowKind::Select => {
            row.value_string = effective.and_then(Value::as_str).unwrap_or_default().to_string();
            row.options = schema_node
                .get("options")
                .and_then(Value::as_array)
                .map(|options| {
                    options.iter().filter_map(Value::as_str).map(str::to_string).collect()
                })
                .unwrap_or_default();
        }
        _ => {}
    }
    rows.push(row);
}

fn render_raw(
    kind: SettingsRowKind,
    schema_node: &Value,
    value_node: Option<&Value>,
    pointer: &str,
    depth: u32,
    rows: &mut Vec<SettingsRow>,
    label: String,
) {
    let effective = match value_node {
        Some(Value::Null) | None => schema_node,
        Some(value) => value,
    };
    let mut row = SettingsRow {
        id: pointer.to_string(),
        kind: kind.as_str().to_string(),
        display_name: label,
        description: description_of(schema_node),
        depth,
        ..SettingsRow::default()
    };
    match kind {
        SettingsRowKind::Boolean => row.value_bool = effective.as_bool().unwrap_or(false),
        SettingsRowKind::Integer => row.value_int = as_i64(effective).unwrap_or(0),
        SettingsRowKind::String => {
            row.value_string = match effective {
                Value::String(text) => text.clone(),
                Value::Null => String::new(),
                other => other.to_string(),
            };
        }
        _ => {}
    }
    rows.push(row);
}

#[allow(clippy::too_many_arguments)]
fn render_spawnable(
    schema_node: &Value,
    value_node: Option<&Value>,
    pointer: &str,
    depth: u32,
    rows: &mut Vec<SettingsRow>,
    label: String,
    description: String,
) {
    // Render sibling fields of `main-list`; `spawnable` itself is schema
    // for new entries, `main-list` is rendered below.
    if let Some(obj) = schema_node.as_object() {
        for (key, child) in obj {
            if METADATA_KEYS.contains(&key.as_str())
                || key == "spawnable"
                || key == "main-list"
                || key == "id-value"
            {
                continue;
            }
            let child_pointer = join_pointer(pointer, key);
            let child_value = value_node.and_then(|value| value.get(key));
            render_at(key, child, child_value, &child_pointer, depth + 1, rows);
        }
    }

    let list_pointer = join_pointer(pointer, "main-list");
    let template = schema_node
        .get("spawnable")
        .and_then(|spawnable| spawnable.get("id-value"))
        .or_else(|| value_node.and_then(|v| v.get("spawnable")).and_then(|s| s.get("id-value")));
    rows.push(SettingsRow {
        id: list_pointer.clone(),
        kind: SettingsRowKind::Spawnable.as_str().to_string(),
        display_name: label,
        description,
        depth,
        can_add: true,
        spawnable_template: template.cloned().unwrap_or_else(|| Value::Object(Map::new())),
        container_path: list_pointer.clone(),
        ..SettingsRow::default()
    });

    let schema_list = schema_node.get("main-list").and_then(Value::as_object);
    let value_list = value_node.and_then(|value| value.get("main-list")).and_then(Value::as_object);

    let mut keys: Vec<String> = Vec::new();
    if let Some(schema_list) = schema_list {
        keys.extend(schema_list.keys().cloned());
    }
    if let Some(value_list) = value_list {
        for key in value_list.keys() {
            if !keys.contains(key) {
                keys.push(key.clone());
            }
        }
    }

    for entry_key in keys {
        let schema_entry = schema_list.and_then(|list| list.get(&entry_key));
        let value_entry = value_list.and_then(|list| list.get(&entry_key));
        let entry_pointer = join_pointer(&list_pointer, &entry_key);
        render_spawnable_entry(
            &entry_key,
            schema_entry,
            value_entry,
            template,
            &entry_pointer,
            &list_pointer,
            depth + 1,
            rows,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn render_spawnable_entry(
    key: &str,
    schema_entry: Option<&Value>,
    value_entry: Option<&Value>,
    template: Option<&Value>,
    pointer: &str,
    container_path: &str,
    depth: u32,
    rows: &mut Vec<SettingsRow>,
) {
    let label = value_entry
        .and_then(|value| value.get("display-name"))
        .or_else(|| schema_entry.and_then(|value| value.get("display-name")))
        .and_then(Value::as_str)
        .filter(|name| !name.trim().is_empty())
        .unwrap_or(key)
        .to_string();
    rows.push(SettingsRow {
        id: pointer.to_string(),
        kind: SettingsRowKind::Entry.as_str().to_string(),
        display_name: label,
        depth,
        removable: true,
        key: key.to_string(),
        container_path: container_path.to_string(),
        ..SettingsRow::default()
    });

    let schema_obj = schema_entry.and_then(Value::as_object);
    let value_obj = value_entry.and_then(Value::as_object);
    let template_obj = template.and_then(Value::as_object);

    let scalar_template = match template {
        Some(Value::Bool(_)) | Some(Value::Number(_)) | Some(Value::String(_)) => template.cloned(),
        Some(Value::Object(obj)) if leaf_type(obj).is_some() => template.cloned(),
        _ if value_obj.is_none()
            && matches!(
                value_entry,
                Some(Value::Bool(_) | Value::Number(_) | Value::String(_))
            ) =>
        {
            value_entry.cloned()
        }
        _ => None,
    };
    if let Some(scalar_schema) = scalar_template {
        render_at(key, &scalar_schema, value_entry, pointer, depth + 1, rows);
        return;
    }

    let mut field_keys: Vec<String> = Vec::new();
    for source in [template_obj, schema_obj, value_obj].into_iter().flatten() {
        for field in source.keys() {
            if field == "id-value" || field == "spawnable" {
                continue;
            }
            if METADATA_KEYS.contains(&field.as_str()) && field != "display-name" {
                continue;
            }
            if !field_keys.contains(field) {
                field_keys.push(field.clone());
            }
        }
    }

    let preferred = ["display-name", "regex", "sources-default", "yt-dlp-args"];
    let mut ordered = Vec::new();
    for field in preferred {
        if field_keys.iter().any(|f| f == field) {
            ordered.push(field.to_string());
        }
    }
    for field in &field_keys {
        if !ordered.contains(field) {
            ordered.push(field.clone());
        }
    }

    for field in ordered {
        let schema_child_owned = merge_template_schema(
            template_obj.and_then(|o| o.get(&field)),
            schema_obj.and_then(|o| o.get(&field)),
        );
        let schema_child = schema_child_owned.as_ref();
        let value_child = value_obj.and_then(|o| o.get(&field));
        let child_pointer = join_pointer(pointer, &field);
        match field.as_str() {
            "display-name" => {
                let scalar = schema_child.cloned().unwrap_or(Value::String(String::new()));
                render_per_site_string(
                    "Name",
                    &scalar,
                    value_child,
                    &child_pointer,
                    depth + 1,
                    rows,
                );
            }
            "regex" => {
                let scalar = schema_child.cloned().unwrap_or(Value::String(String::new()));
                render_per_site_string(
                    "Regex for the site source URL",
                    &scalar,
                    value_child,
                    &child_pointer,
                    depth + 1,
                    rows,
                );
            }
            "sources-default" => {
                let empty = Value::Object(Map::new());
                render_sources_default(
                    schema_child.unwrap_or(&empty),
                    value_child,
                    &child_pointer,
                    depth + 1,
                    rows,
                );
            }
            "yt-dlp-args" => {
                let mut schema_leaf =
                    schema_child.cloned().unwrap_or_else(|| Value::Object(Map::new()));
                if let Value::Object(map) = &mut schema_leaf {
                    map.entry("type".to_string())
                        .or_insert_with(|| Value::String("string".to_string()));
                    map.entry("value".to_string()).or_insert(Value::Null);
                    map.entry("default".to_string()).or_insert(Value::Null);
                    map.entry("display-name".to_string())
                        .or_insert_with(|| Value::String("yt-dlp Arguments".to_string()));
                    map.entry("description".to_string()).or_insert_with(|| {
                        Value::String(
                            "Arguments appended to yt-dlp for URLs matching this site".to_string(),
                        )
                    });
                } else {
                    let mut map = Map::new();
                    map.insert("type".to_string(), Value::String("string".to_string()));
                    map.insert("value".to_string(), Value::Null);
                    map.insert("default".to_string(), Value::Null);
                    map.insert(
                        "display-name".to_string(),
                        Value::String("yt-dlp Arguments".to_string()),
                    );
                    map.insert(
                        "description".to_string(),
                        Value::String(
                            "Arguments appended to yt-dlp for URLs matching this site".to_string(),
                        ),
                    );
                    schema_leaf = Value::Object(map);
                }
                let label = label_of(&field, &schema_leaf);
                let description = description_of(&schema_leaf);
                render_control(
                    &schema_leaf,
                    value_child,
                    &child_pointer,
                    depth + 1,
                    rows,
                    LeafType::String,
                    label,
                    description,
                );
            }
            _ => {
                if let Some(schema_child) = schema_child {
                    render_at(&field, schema_child, value_child, &child_pointer, depth + 1, rows);
                } else if let Some(value_child) = value_child {
                    render_at(
                        &field,
                        value_child,
                        Some(value_child),
                        &child_pointer,
                        depth + 1,
                        rows,
                    );
                }
            }
        }
    }
}

/// Overlays `actual` schema onto `template`, recursing into object fields.
fn merge_template_schema(template: Option<&Value>, actual: Option<&Value>) -> Option<Value> {
    match (template, actual) {
        (None, None) => None,
        (Some(template), None) => Some(template.clone()),
        (None, Some(actual)) => Some(actual.clone()),
        (Some(template), Some(actual)) => {
            Some(merge_schema_values(template.clone(), actual.clone()))
        }
    }
}

fn merge_schema_values(mut template: Value, actual: Value) -> Value {
    match (&mut template, actual) {
        (Value::Object(template_map), Value::Object(actual_map)) => {
            for (key, actual_value) in actual_map {
                if let Some(template_value) = template_map.get_mut(&key) {
                    let existing = std::mem::replace(template_value, Value::Null);
                    *template_value = merge_schema_values(existing, actual_value);
                } else {
                    template_map.insert(key, actual_value);
                }
            }
            template
        }
        (_, actual) => actual,
    }
}

fn render_per_site_string(
    fallback_label: &str,
    schema_node: &Value,
    value_node: Option<&Value>,
    pointer: &str,
    depth: u32,
    rows: &mut Vec<SettingsRow>,
) {
    let label = schema_node
        .get("display-name")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
        .unwrap_or(fallback_label)
        .to_string();
    let description = description_of(schema_node);
    let effective = match value_node {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Null) | None => raw_or_value(schema_node).unwrap_or_default(),
        Some(other) => other.to_string(),
    };
    rows.push(SettingsRow {
        id: pointer.to_string(),
        kind: SettingsRowKind::String.as_str().to_string(),
        display_name: label,
        description,
        depth,
        value_string: effective,
        ..SettingsRow::default()
    });
}

fn raw_or_value(node: &Value) -> Option<String> {
    match node {
        Value::String(text) => Some(text.clone()),
        Value::Object(_) => node
            .get("value")
            .and_then(Value::as_str)
            .or_else(|| node.get("default").and_then(Value::as_str))
            .map(str::to_string),
        _ => None,
    }
}

fn render_sources_default(
    schema_node: &Value,
    value_node: Option<&Value>,
    pointer: &str,
    depth: u32,
    rows: &mut Vec<SettingsRow>,
) {
    let label = schema_node
        .get("display-name")
        .and_then(Value::as_str)
        .unwrap_or("Defaults for sources")
        .to_string();
    let description = description_of(schema_node);
    rows.push(SettingsRow {
        id: pointer.to_string(),
        kind: SettingsRowKind::Group.as_str().to_string(),
        display_name: label,
        description,
        depth,
        ..SettingsRow::default()
    });
    let schema_obj = schema_node.as_object();
    let value_obj = value_node.and_then(Value::as_object);
    for field in ["video", "audio", "combined"] {
        let schema_child =
            schema_obj.and_then(|o| o.get(field)).cloned().unwrap_or(Value::String(String::new()));
        let value_child = value_obj.and_then(|o| o.get(field));
        let child_pointer = join_pointer(pointer, field);
        render_per_site_string(
            &label_of(field, &schema_child),
            &schema_child,
            value_child,
            &child_pointer,
            depth + 1,
            rows,
        );
    }
}

fn leaf_type(obj: &Map<String, Value>) -> Option<LeafType> {
    if let Some(type_name) = obj.get("type").and_then(Value::as_str) {
        return match type_name {
            "boolean" | "bool" | "toggle" => Some(LeafType::Boolean),
            "integer" | "int" => Some(LeafType::Integer),
            "string" | "text" => Some(LeafType::String),
            "select" | "choice" | "enum" => Some(LeafType::Select),
            _ => None,
        };
    }
    let has_wrapper = obj.contains_key("value") || obj.contains_key("default");
    if !has_wrapper {
        return None;
    }
    let sample = obj
        .get("value")
        .filter(|v| !v.is_null())
        .or_else(|| obj.get("default").filter(|v| !v.is_null()));
    match sample {
        Some(Value::Bool(_)) => Some(LeafType::Boolean),
        Some(Value::Number(number)) if number.is_i64() || number.is_u64() => {
            Some(LeafType::Integer)
        }
        Some(Value::String(_)) => Some(LeafType::String),
        _ => Some(LeafType::String),
    }
}

fn effective_value<'a>(schema_node: &'a Value, value_node: Option<&'a Value>) -> Option<&'a Value> {
    value_node
        .and_then(|value| value.get("value"))
        .filter(|v| !v.is_null())
        .or_else(|| value_node.and_then(|value| value.get("default")).filter(|v| !v.is_null()))
        .or_else(|| schema_node.get("value").filter(|v| !v.is_null()))
        .or_else(|| schema_node.get("default").filter(|v| !v.is_null()))
}

fn as_i64(value: &Value) -> Option<i64> {
    value.as_i64().or_else(|| value.as_u64().and_then(|u| i64::try_from(u).ok()))
}

fn label_of(key: &str, node: &Value) -> String {
    node.get("display-name")
        .and_then(Value::as_str)
        .filter(|name| !name.trim().is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| humanize(key))
}

fn description_of(node: &Value) -> String {
    node.get("description").and_then(Value::as_str).unwrap_or_default().to_string()
}

fn humanize(key: &str) -> String {
    let spaced = key.replace(['-', '_'], " ");
    let mut chars = spaced.chars();
    match chars.next() {
        Some(first) => first.to_ascii_uppercase().to_string() + chars.as_str(),
        None => String::new(),
    }
}

/// JSON-pointer escape for one reference token.
pub fn escape_pointer_token(token: &str) -> String {
    token.replace('~', "~0").replace('/', "~1")
}

/// Unescapes one JSON-pointer reference token.
pub fn unescape_pointer_token(token: &str) -> String {
    token.replace("~1", "/").replace("~0", "~")
}

/// Joins `pointer` with escaped `key`.
pub fn join_pointer(pointer: &str, key: &str) -> String {
    let key = escape_pointer_token(key);
    if pointer.is_empty() {
        format!("/{key}")
    } else {
        format!("{}/{key}", pointer.trim_end_matches('/'))
    }
}

/// Returns the value at `pointer`, or `None`.
pub fn get_pointer<'a>(root: &'a Value, pointer: &str) -> Option<&'a Value> {
    if pointer.is_empty() {
        return Some(root);
    }
    let mut current = root;
    for token in pointer.trim_start_matches('/').split('/') {
        let token = unescape_pointer_token(token);
        match current {
            Value::Object(map) => current = map.get(&token)?,
            Value::Array(items) => current = items.get(token.parse::<usize>().ok()?)?,
            _ => return None,
        }
    }
    Some(current)
}

/// Sets `value` at `pointer`, creating intermediate objects, returning an
/// error when a parent exists but is not an object.
pub fn set_pointer(root: &mut Value, pointer: &str, value: Value) -> Result<(), String> {
    if pointer.is_empty() {
        *root = value;
        return Ok(());
    }
    let tokens: Vec<String> =
        pointer.trim_start_matches('/').split('/').map(unescape_pointer_token).collect();
    set_pointer_tokens(root, &tokens, value)
}

fn set_pointer_tokens(root: &mut Value, tokens: &[String], value: Value) -> Result<(), String> {
    let Some((first, rest)) = tokens.split_first() else {
        *root = value;
        return Ok(());
    };
    let map = match root {
        Value::Object(map) => map,
        other => return Err(format!("{first}: parent is not an object ({other})")),
    };
    if rest.is_empty() {
        map.insert(first.clone(), value);
        return Ok(());
    }
    let entry = map.entry(first.clone()).or_insert_with(|| Value::Object(Map::new()));
    if entry.is_null() {
        *entry = Value::Object(Map::new());
    }
    set_pointer_tokens(entry, rest, value)
}

/// Removes the key `key` from the object at `pointer`, returning whether a
/// value was removed.
pub fn remove_pointer_key(root: &mut Value, pointer: &str, key: &str) -> bool {
    let tokens: Vec<String> = if pointer.is_empty() {
        Vec::new()
    } else {
        pointer.trim_start_matches('/').split('/').map(unescape_pointer_token).collect()
    };
    remove_pointer_key_walk(root, &tokens, key)
}

fn remove_pointer_key_walk(root: &mut Value, tokens: &[String], key: &str) -> bool {
    let Some((first, rest)) = tokens.split_first() else {
        return match root {
            Value::Object(map) => map.remove(key).is_some(),
            _ => false,
        };
    };
    let Value::Object(map) = root else { return false };
    let Some(child) = map.get_mut(first) else { return false };
    remove_pointer_key_walk(child, rest, key)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn render(schema: &str, user: Option<&str>) -> Vec<SettingsRow> {
        render_form(schema, user)
    }

    #[test]
    fn editor_tracks_unsaved_changes_discard_and_save() {
        let dir = std::env::temp_dir().join(format!("flatline-editor-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("settings.json");
        let mut editor = SettingsEditor::open(bundled_settings_json(), &path).expect("open");
        assert!(!editor.is_dirty());
        assert!(!path.is_file(), "opening must not write the file");

        let pointer = "/Player-Settings/SponsorBlock/sponsor/value";
        editor.set_value(pointer, Value::Bool(false)).expect("stage");
        assert!(editor.is_dirty());
        editor.discard();
        assert!(!editor.is_dirty());
        editor.set_value(pointer, Value::Bool(false)).expect("stage again");
        editor.save_to_file(&path).expect("save");
        assert!(!editor.is_dirty());
        assert!(path.is_file());
        let doc = parse_document(&std::fs::read_to_string(&path).expect("read")).expect("parses");
        assert_eq!(get_pointer(&doc, pointer), Some(&Value::Bool(false)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn canonical_leaves_render_with_type_label_description_and_value() {
        let schema = r#"{
            "Player-Settings": {
                "display-name": "Player",
                "Pre-Buffer": {
                    "display-name": "Pre-Buffer Duration",
                    "description": "Seconds",
                    "type": "integer",
                    "minimum": 0,
                    "maximum": 60,
                    "default": 10,
                    "value": null
                },
                "SponsorBlock": {
                    "sponsor": {
                        "display-name": "Sponsor",
                        "type": "boolean",
                        "default": true,
                        "value": null
                    }
                }
            }
        }"#;
        let rows = render(schema, None);
        let integer = rows.iter().find(|row| row.kind == "integer").expect("integer row");
        assert_eq!(integer.display_name, "Pre-Buffer Duration");
        assert_eq!(integer.description, "Seconds");
        assert_eq!(integer.value_int, 10);
        assert!(integer.has_minimum && integer.has_maximum);
        assert_eq!(integer.minimum, 0);
        assert_eq!(integer.maximum, 60);
        assert_eq!(integer.id, "/Player-Settings/Pre-Buffer/value");

        let toggle = rows.iter().find(|row| row.kind == "boolean").expect("toggle row");
        assert_eq!(toggle.display_name, "Sponsor");
        assert!(toggle.value_bool);
        assert_eq!(toggle.id, "/Player-Settings/SponsorBlock/sponsor/value");
    }

    #[test]
    fn user_values_override_defaults_and_null_inherits_default() {
        let schema = r#"{"A":{"x":{"type":"boolean","default":true,"value":null}}}"#;
        let rows = render(schema, Some(r#"{"A":{"x":{"value":false}}}"#));
        assert!(!rows.iter().find(|row| row.kind == "boolean").expect("toggle").value_bool);
        let rows = render(schema, Some(r#"{"A":{"x":{"value":null}}}"#));
        assert!(rows.iter().find(|row| row.kind == "boolean").expect("toggle").value_bool);
    }

    #[test]
    fn raw_scalar_leaves_render_with_inferred_types() {
        let schema = r#"{"A":{"name":"hello","count":3,"flag":true,"nested":{"x":""}}}"#;
        let rows = render(schema, None);
        assert!(rows.iter().any(|row| row.kind == "string" && row.display_name == "Name"));
        assert!(rows.iter().any(|row| row.kind == "integer" && row.display_name == "Count"));
        assert!(rows.iter().any(|row| row.kind == "boolean" && row.display_name == "Flag"));
    }

    #[test]
    fn select_renders_options_and_current_value() {
        let schema = r#"{"A":{"level":{"type":"select","options":["DEBUG","NOTICE"],"default":"NOTICE","value":"DEBUG"}}}"#;
        let rows = render(schema, None);
        let select = rows.iter().find(|row| row.kind == "select").expect("select");
        assert_eq!(select.options, vec!["DEBUG".to_string(), "NOTICE".to_string()]);
        assert_eq!(select.value_string, "DEBUG");
    }

    #[test]
    fn spawnable_renders_existing_entries_and_template_fields() {
        let schema = r#"{
            "Video-Settings": {
                "per-site": {
                    "display-name": "Per-Site",
                    "spawnable": {"id-value": {
                        "display-name": "",
                        "regex": "",
                        "sources-default": {"video":"","audio":"","combined":""},
                        "yt-dlp-args": {"type":"string","value":null,"default":null}
                    }},
                    "main-list": {
                        "Youtube": {
                            "regex": "youtube",
                            "sources-default": {"video":"720","audio":"","combined":""}
                        }
                    }
                }
            }
        }"#;
        let rows = render(schema, None);
        let spawnable = rows.iter().find(|row| row.kind == "spawnable").expect("spawnable");
        assert_eq!(spawnable.id, "/Video-Settings/per-site/main-list");
        assert!(spawnable.can_add);
        let entry = rows.iter().find(|row| row.kind == "entry").expect("entry");
        assert_eq!(entry.key, "Youtube");
        assert_eq!(entry.display_name, "Youtube");
        assert!(entry.removable);
        let regex = rows
            .iter()
            .find(|row| row.id == "/Video-Settings/per-site/main-list/Youtube/regex")
            .expect("regex");
        assert_eq!(regex.value_string, "youtube");
        let video = rows
            .iter()
            .find(|row| {
                row.id == "/Video-Settings/per-site/main-list/Youtube/sources-default/video"
            })
            .expect("video");
        assert_eq!(video.value_string, "720");
        assert!(
            rows.iter().any(|row| row.id.ends_with("/yt-dlp-args/value") && row.kind == "string")
        );
    }

    #[test]
    fn user_only_per_site_entries_render() {
        let schema =
            r#"{"Video-Settings":{"per-site":{"spawnable":{"id-value":{}},"main-list":{}}}}"#;
        let user = r#"{"Video-Settings":{"per-site":{"main-list":{"Twitch":{"regex":"twitch"}}}}}"#;
        let rows = render(schema, Some(user));
        assert!(rows.iter().any(|row| row.kind == "entry" && row.key == "Twitch"));
        assert!(
            rows.iter()
                .find(|row| row.id == "/Video-Settings/per-site/main-list/Twitch/regex")
                .expect("regex")
                .value_string
                == "twitch"
        );
    }

    #[test]
    fn set_pointer_creates_intermediate_objects_and_removes_keys() {
        let mut root = Value::Object(Map::new());
        set_pointer(&mut root, "/A/B/value", Value::Bool(true)).expect("set");
        assert_eq!(get_pointer(&root, "/A/B/value"), Some(&Value::Bool(true)));
        assert!(remove_pointer_key(&mut root, "/A", "B"));
        assert!(get_pointer(&root, "/A/B").is_none());
    }

    #[test]
    fn bundled_schema_renders_every_section() {
        let rows = render_form(bundled_settings_json(), None);
        assert!(!rows.is_empty());
        let sponsorblock = rows
            .iter()
            .find(|row| row.id == "/Player-Settings/SponsorBlock/sponsor/value")
            .expect("sponsor");
        assert_eq!(sponsorblock.kind, "boolean");
        let ids: Vec<&str> = rows.iter().map(|row| row.id.as_str()).collect();
        assert!(ids.contains(&"/Video-Settings/per-site/main-list"));
        assert!(ids.contains(&"/Video-Settings/per-site/main-list/Youtube/regex"));
    }

    #[test]
    fn set_value_in_file_seeds_missing_file_from_schema_and_sets_value() {
        let dir = std::env::temp_dir().join(format!("flatline-form-{}", std::process::id()));
        let path = dir.join("settings.json");
        let _ = std::fs::remove_file(&path);
        set_value_in_file(
            &path,
            bundled_settings_json(),
            "/Player-Settings/SponsorBlock/sponsor/value",
            Value::Bool(false),
        )
        .expect("set");
        let written = std::fs::read_to_string(&path).expect("written");
        let doc = parse_document(&written).expect("parses");
        assert_eq!(
            get_pointer(&doc, "/Player-Settings/SponsorBlock/sponsor/value"),
            Some(&Value::Bool(false))
        );
        // A seeded file keeps every other schema key.
        assert!(get_pointer(&doc, "/Video-Settings/per-site/main-list").is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn set_value_in_file_replaces_existing_documents() {
        let dir =
            std::env::temp_dir().join(format!("flatline-form-replace-{}", std::process::id()));
        let path = dir.join("settings.json");
        let _ = std::fs::remove_file(&path);
        set_value_in_file(
            &path,
            bundled_settings_json(),
            "/Player-Settings/SponsorBlock/sponsor/value",
            Value::Bool(false),
        )
        .expect("first set");
        set_value_in_file(
            &path,
            bundled_settings_json(),
            "/Player-Settings/SponsorBlock/intro/value",
            Value::Bool(false),
        )
        .expect("second set");
        let doc = parse_document(&std::fs::read_to_string(&path).expect("read")).expect("parses");
        assert_eq!(
            get_pointer(&doc, "/Player-Settings/SponsorBlock/sponsor/value"),
            Some(&Value::Bool(false))
        );
        assert_eq!(
            get_pointer(&doc, "/Player-Settings/SponsorBlock/intro/value"),
            Some(&Value::Bool(false))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn set_value_in_file_refuses_to_clobber_unparsable_files() {
        let dir = std::env::temp_dir().join(format!("flatline-form-bad-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("settings.json");
        std::fs::write(&path, "{ not json").expect("write");
        assert!(
            set_value_in_file(&path, bundled_settings_json(), "/A", Value::Bool(true)).is_err()
        );
        let content = std::fs::read_to_string(&path).expect("still there");
        assert_eq!(content, "{ not json");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn add_spawnable_entry_finds_nested_spawnable_templates() {
        let dir =
            std::env::temp_dir().join(format!("flatline-form-nested-spawn-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("settings.json");
        let schema = r#"{
            "Custom": {
                "spawnable": {"id-value": {
                    "profile": {
                        "labels": {
                            "spawnable": {"id-value": {"name": {"type":"string","value":"","default":""}}},
                            "main-list": {}
                        }
                    }
                }},
                "main-list": {"X": {"profile": {}}}
            }
        }"#;
        // Seed the user document from the schema, then add inside X.
        let mut document = parse_document(schema).expect("schema");
        document["Custom"]["main-list"]["X"]["profile"]["labels"] = serde_json::json!({});
        std::fs::write(&path, serde_json::to_string_pretty(&document).expect("serialize"))
            .expect("write");

        let nested_list = "/Custom/main-list/X/profile/labels/main-list";
        let key =
            add_spawnable_entry_in_file(&path, schema, nested_list, "New").expect("nested add");
        let doc = parse_document(&std::fs::read_to_string(&path).expect("read")).expect("parses");
        let entry = get_pointer(&doc, &join_pointer(nested_list, &key)).expect("nested entry");
        assert!(entry.get("name").is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn add_spawnable_entry_materializes_scalar_and_canonical_id_value_templates() {
        let dir =
            std::env::temp_dir().join(format!("flatline-form-scalar-spawn-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");

        let scalar_path = dir.join("scalar.json");
        let scalar_schema = r#"{"Tags":{"spawnable":{"id-value":""},"main-list":{}}}"#;
        let key =
            add_spawnable_entry_in_file(&scalar_path, scalar_schema, "/Tags/main-list", "New")
                .expect("scalar add");
        let doc =
            parse_document(&std::fs::read_to_string(&scalar_path).expect("read")).expect("parses");
        assert_eq!(
            get_pointer(&doc, &join_pointer("/Tags/main-list", &key)),
            Some(&Value::String(String::new()))
        );

        let canonical_path = dir.join("canonical.json");
        let canonical_schema = r#"{"Flags":{"spawnable":{"id-value":{"type":"boolean","value":true,"default":false}},"main-list":{}}}"#;
        let key = add_spawnable_entry_in_file(
            &canonical_path,
            canonical_schema,
            "/Flags/main-list",
            "New",
        )
        .expect("canonical add");
        let doc = parse_document(&std::fs::read_to_string(&canonical_path).expect("read"))
            .expect("parses");
        let entry = get_pointer(&doc, &join_pointer("/Flags/main-list", &key)).expect("entry");
        assert_eq!(entry.get("type"), Some(&Value::String("boolean".to_string())));
        assert_eq!(entry.get("value"), Some(&Value::Bool(true)));
        assert_eq!(entry.get("default"), Some(&Value::Bool(false)));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn add_and_remove_spawnable_entries() {
        let dir = std::env::temp_dir().join(format!("flatline-form-spawn-{}", std::process::id()));
        let path = dir.join("settings.json");
        let _ = std::fs::remove_file(&path);
        let list = "/Video-Settings/per-site/main-list";
        let key = add_spawnable_entry_in_file(&path, bundled_settings_json(), list, "NewSite")
            .expect("add");
        assert_eq!(key, "NewSite");
        let key2 = add_spawnable_entry_in_file(&path, bundled_settings_json(), list, "NewSite")
            .expect("add 2");
        assert_eq!(key2, "NewSite2");
        let doc = parse_document(&std::fs::read_to_string(&path).expect("read")).expect("parses");
        let entry = get_pointer(&doc, &join_pointer(list, &key)).expect("entry");
        assert!(entry.get("regex").is_some());
        assert!(entry.get("sources-default").is_some());
        assert!(entry.get("yt-dlp-args").is_some());
        assert!(entry.get("display-name").is_some());
        assert!(remove_spawnable_entry_in_file(&path, bundled_settings_json(), list, &key).is_ok());
        let doc = parse_document(&std::fs::read_to_string(&path).expect("read")).expect("parses");
        assert!(get_pointer(&doc, &join_pointer(list, &key)).is_none());
        assert!(get_pointer(&doc, &join_pointer(list, &key2)).is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn scalar_spawnable_id_value_renders_one_generated_control_per_entry() {
        let schema = r#"{
            "Tags": {
                "spawnable": {"id-value": {"type":"string","value":"","default":""}},
                "main-list": {"A": "hello", "B": "world"}
            }
        }"#;
        let rows = render_form(schema, None);
        assert!(
            rows.iter()
                .any(|row| row.id == "/Tags/main-list/A/value" || row.id == "/Tags/main-list/A")
        );
        assert!(
            rows.iter()
                .any(|row| row.id == "/Tags/main-list/B/value" || row.id == "/Tags/main-list/B")
        );
    }

    #[test]
    fn nested_custom_spawnable_fields_render_recursively() {
        let schema = r#"{
            "Custom": {
                "spawnable": {"id-value": {
                    "profile": {
                        "display-name": "Profile",
                        "enabled": {"type":"boolean","value":true,"default":false},
                        "labels": {
                            "spawnable": {"id-value": {"name": {"type":"string","value":"","default":""}}},
                            "main-list": {}
                        }
                    }
                }},
                "main-list": {"X": {"profile": {}}}
            }
        }"#;
        let rows = render_form(schema, None);
        assert!(
            rows.iter().any(|row| row.id == "/Custom/main-list/X/profile/enabled/value"
                && row.kind == "boolean")
        );
        assert!(rows.iter().any(|row| row.id == "/Custom/main-list/X/profile/labels/main-list"));
    }

    #[test]
    fn any_spawnable_container_with_id_value_renders_generated_controls() {
        let schema = r#"{
            "Custom": {
                "display-name": "Custom",
                "spawnable": {"id-value": {
                    "enabled": {"type":"boolean","value":true,"default":false,"display-name":"Enabled"},
                    "count": {"type":"integer","value":2,"default":1,"minimum":1,"maximum":4}
                }},
                "main-list": {"X": {}}
            }
        }"#;
        let rows = render_form(schema, None);
        assert!(rows.iter().any(|row| row.kind == "spawnable" && row.id == "/Custom/main-list"));
        assert!(
            rows.iter()
                .any(|row| row.id == "/Custom/main-list/X/enabled/value" && row.kind == "boolean")
        );
        assert!(
            rows.iter()
                .any(|row| row.id == "/Custom/main-list/X/count/value" && row.kind == "integer")
        );
    }

    #[test]
    fn pointer_tokens_are_escaped() {
        let pointer = join_pointer("/A", "x/y~z");
        assert_eq!(pointer, "/A/x~1y~0z");
        let mut root = Value::Object(Map::new());
        set_pointer(&mut root, &pointer, Value::Bool(true)).expect("set");
        assert_eq!(get_pointer(&root, &pointer), Some(&Value::Bool(true)));
    }
}
