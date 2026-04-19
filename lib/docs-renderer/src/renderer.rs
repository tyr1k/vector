use std::collections::{HashMap, VecDeque};

use anyhow::Result;
use serde::Serialize;
use serde_json::{Map, Value};
use snafu::Snafu;
use tracing::debug;
use vector_config::schema::parser::query::{
    OneOrMany, QueryError, QueryableSchema, SchemaQuerier, SchemaType, SimpleSchema,
};
use vector_config_common::{
    attributes::CustomAttribute,
    constants,
    schema::{InstanceType, ObjectValidation, Schema, SchemaObject, SingleOrVec},
};

#[derive(Debug, Snafu)]
pub enum RenderError {
    #[snafu(display("rendering failed: {reason}"))]
    Failed { reason: String },

    #[snafu(display("query error during rendering: {source}"), context(false))]
    Query { source: QueryError },
}

#[derive(Serialize)]
#[serde(transparent)]
pub struct RenderData {
    root: Value,
}

impl RenderData {
    fn with_mut_object<F, V>(&mut self, f: F) -> V
    where
        F: FnOnce(&mut Map<String, Value>) -> V,
    {
        let map = self
            .root
            .as_object_mut()
            .expect("Render data should always have an object value as root.");

        f(map)
    }

    pub fn write<V: Into<Value>>(&mut self, path: &str, value: V) {
        if !path.starts_with('/') {
            panic!("Paths must always start with a leading forward slash (`/`).");
        }

        self.with_mut_object(|map| {
            let mut segments = path
                .split('/')
                .filter(|segment| !segment.is_empty())
                .collect::<VecDeque<_>>();

            let key = segments.pop_back().expect("Path must end with a key.");
            let mut destination = map;

            while let Some(segment) = segments.pop_front() {
                if destination.contains_key(segment) {
                    match destination.get_mut(segment) {
                        Some(Value::Object(next)) => {
                            destination = next;
                            continue;
                        }
                        Some(_) => {
                            panic!("Only leaf nodes should be allowed to be non-object values.")
                        }
                        None => unreachable!("Already asserted that the given key exists."),
                    }
                } else {
                    destination.insert(segment.to_string(), Value::Object(Map::new()));

                    match destination.get_mut(segment) {
                        Some(Value::Object(next)) => {
                            destination = next;
                        }
                        _ => panic!("New object was just inserted."),
                    }
                }
            }

            destination.insert(key.to_string(), value.into());
        });
    }

    pub fn delete(&mut self, path: &str) -> bool {
        if !path.starts_with('/') {
            panic!("Paths must always start with a leading forward slash (`/`).");
        }

        self.with_mut_object(|map| {
            let mut segments = path
                .split('/')
                .filter(|segment| !segment.is_empty())
                .collect::<VecDeque<_>>();

            let key = segments
                .pop_back()
                .expect("Path cannot point directly to the root. Use `clear` instead.");

            let mut destination = map;

            while let Some(segment) = segments.pop_front() {
                match destination.get_mut(segment) {
                    Some(Value::Object(next)) => {
                        destination = next;
                        continue;
                    }
                    Some(_) => panic!("Only leaf nodes should be allowed to be non-object values."),
                    None => return false,
                }
            }

            destination.remove(key).is_some()
        })
    }

    pub fn exists(&self, path: &str) -> bool {
        if !path.starts_with('/') {
            panic!("Paths must always start with a leading forward slash (`/`).");
        }

        if path == "/" {
            return true;
        }

        self.root.pointer(path).is_some()
    }

    pub fn merge(&mut self, other: Self) {
        merge_values(&mut self.root, other.root);
    }

    pub fn into_value(self) -> Value {
        self.root
    }

    pub fn from_value(root: Value) -> Self {
        Self { root }
    }
}

impl Default for RenderData {
    fn default() -> Self {
        Self {
            root: Value::Object(Map::new()),
        }
    }
}

fn merge_values(left: &mut Value, right: Value) {
    match (left, right) {
        (Value::Object(left_map), Value::Object(right_map)) => {
            for (key, right_value) in right_map {
                match left_map.get_mut(&key) {
                    Some(left_value) => merge_values(left_value, right_value),
                    None => {
                        left_map.insert(key, right_value);
                    }
                }
            }
        }
        (Value::Array(left_items), Value::Array(right_items)) => {
            left_items.extend(right_items);
        }
        (Value::Array(left_items), right_value) => {
            left_items.push(right_value);
        }
        _ => {}
    }
}

pub struct SchemaRenderer<'a, T> {
    querier: &'a SchemaQuerier,
    schema: T,
    data: RenderData,
}

impl<'a, T> SchemaRenderer<'a, T>
where
    T: QueryableSchema,
{
    pub fn new(querier: &'a SchemaQuerier, schema: T) -> Self {
        Self {
            querier,
            schema,
            data: RenderData::default(),
        }
    }

    pub fn render(self) -> Result<RenderData, RenderError> {
        let Self {
            querier,
            schema,
            mut data,
        } = self;

        if queryable_has_flag_attribute(&schema, constants::DOCS_META_HIDDEN)? {
            debug!("Schema is marked as hidden. Skipping rendering.");
            return Ok(data);
        }

        if queryable_has_flag_attribute(&schema, constants::DOCS_META_TYPE_OVERRIDE)? {
            debug!("Schema has overridden type.");
            data.write("/type", "blank");
            apply_schema_description(&schema, &mut data)?;
            return Ok(data);
        }

        render_bare_schema(querier, &schema, &mut data)?;

        if data.delete("/type/array/items/description") {
            debug!("Cleared description for items schema from top-level array schema.");
        }

        apply_schema_default_value(&schema, &mut data)?;
        apply_schema_scalar_constraints(&schema, &mut data)?;
        apply_schema_examples(&schema, &mut data)?;
        apply_schema_metadata(&schema, &mut data)?;
        apply_schema_description(&schema, &mut data)?;

        Ok(data)
    }
}

fn render_bare_schema<T: QueryableSchema>(
    querier: &SchemaQuerier,
    schema: &T,
    data: &mut RenderData,
) -> Result<(), RenderError> {
    if let Some(reference) = schema.reference() {
        let resolved = querier.resolve_ref(reference)?;
        let rendered = SchemaRenderer::new(querier, resolved).render()?;
        data.merge(rendered);
        return Ok(());
    }

    match schema.schema_type() {
        SchemaType::AllOf(subschemas) => {
            for subschema in subschemas {
                let rendered_subschema = SchemaRenderer::new(querier, subschema).render()?;
                data.merge(rendered_subschema);
            }
        }
        SchemaType::OneOf(subschemas) => {
            render_union_schema(querier, schema, subschemas, data)?;
        }
        SchemaType::AnyOf(subschemas) => {
            render_union_schema(querier, schema, subschemas, data)?;
        }
        SchemaType::Constant(const_value) => {
            let rendered_const_type = get_rendered_value_type(schema, const_value)?;
            data.write(
                format!("/type/{rendered_const_type}/const").as_str(),
                const_value.clone(),
            );
        }
        SchemaType::Enum(enum_values) => {
            let mut type_map: HashMap<String, Vec<Value>> = HashMap::new();

            for enum_value in enum_values {
                let rendered_enum_type = get_rendered_value_type(schema, enum_value)?;
                let type_group_entry = type_map.entry(rendered_enum_type).or_default();
                type_group_entry.push(enum_value.clone());
            }

            let structured_type_map = type_map
                .into_iter()
                .map(|(key, values)| {
                    let mut enum_map = Map::new();

                    for value in values {
                        enum_map.insert(enum_key_segment(&value), Value::String(String::new()));
                    }

                    let mut nested = Map::new();
                    nested.insert("enum".into(), Value::Object(enum_map));

                    (key, Value::Object(nested))
                })
                .collect::<Map<String, Value>>();

            data.write("/type", structured_type_map);
        }
        SchemaType::Typed(instance_types) => {
            render_typed_schema(querier, schema, instance_types, data)?;
        }
    }

    Ok(())
}

fn apply_schema_default_value<T: QueryableSchema>(
    schema: &T,
    data: &mut RenderData,
) -> Result<(), RenderError> {
    let Some(metadata) = schema.as_schema_object().metadata.as_ref() else {
        return Ok(());
    };

    let Some(default_value) = metadata.default.as_ref() else {
        return Ok(());
    };

    let Some(rendered_type) = get_primary_rendered_type(data) else {
        return Ok(());
    };

    match rendered_type.as_str() {
        "object" | "array" => return Ok(()),
        _ => {}
    }

    data.write(
        format!("/type/{rendered_type}/default").as_str(),
        default_value.clone(),
    );

    Ok(())
}

fn apply_schema_scalar_constraints<T: QueryableSchema>(
    schema: &T,
    data: &mut RenderData,
) -> Result<(), RenderError> {
    let Some(rendered_type) = get_primary_rendered_type(data) else {
        return Ok(());
    };

    let schema_object = schema.as_schema_object();

    if let Some(const_value) = schema_object.const_value.as_ref() {
        if value_matches_rendered_type(const_value, rendered_type.as_str()) {
            data.write(
                format!("/type/{rendered_type}/const").as_str(),
                const_value.clone(),
            );
        }
    }

    if let Some(enum_values) = schema_object.enum_values.as_ref() {
        let compatible_values = enum_values
            .iter()
            .filter(|value| value_matches_rendered_type(value, rendered_type.as_str()))
            .cloned()
            .collect::<Vec<_>>();

        if !compatible_values.is_empty() {
            let mut enum_map = Map::new();

            for value in compatible_values {
                enum_map.insert(enum_key_segment(&value), Value::String(String::new()));
            }

            data.write(
                format!("/type/{rendered_type}/enum").as_str(),
                Value::Object(enum_map),
            );
        }
    }

    Ok(())
}

fn apply_schema_examples<T: QueryableSchema>(
    schema: &T,
    data: &mut RenderData,
) -> Result<(), RenderError> {
    let examples = collect_schema_examples(schema);

    if examples.is_empty() {
        return Ok(());
    }

    let Some(rendered_type) = get_primary_rendered_type(data) else {
        return Ok(());
    };

    data.write(
        format!("/type/{rendered_type}/examples").as_str(),
        Value::Array(examples),
    );

    Ok(())
}

fn value_matches_rendered_type(value: &Value, rendered_type: &str) -> bool {
    match (value, rendered_type) {
        (Value::Null, "null") => true,
        (Value::Bool(_), "bool") => true,
        (Value::String(_), "string") => true,
        (Value::Array(_), "array") => true,
        (Value::Object(_), "object") => true,
        (Value::Number(number), "int") => number.is_i64(),
        (Value::Number(number), "uint") => number.is_u64(),
        (Value::Number(_), "float") => true,
        _ => false,
    }
}

fn enum_key_segment(value: &Value) -> String {
    match value {
        Value::Null => "null".to_string(),
        Value::Bool(v) => v.to_string(),
        Value::String(v) => v.clone(),
        Value::Number(v) => v.to_string(),
        Value::Array(_) | Value::Object(_) => serde_json::to_string(value).unwrap_or_default(),
    }
}

fn apply_schema_metadata<T: QueryableSchema>(
    schema: &T,
    data: &mut RenderData,
) -> Result<(), RenderError> {
    if queryable_has_flag_attribute(schema, constants::DOCS_META_TEMPLATEABLE)?
        && data.exists("/type/string")
    {
        data.write("/type/string/syntax", "template");
    }

    Ok(())
}

fn apply_schema_description<T: QueryableSchema>(
    schema: &T,
    data: &mut RenderData,
) -> Result<(), RenderError> {
    if let Some(description) = render_schema_description(schema)? {
        data.write("/description", description);
    }

    Ok(())
}

fn get_rendered_value_type<T: QueryableSchema>(
    schema: T,
    value: &Value,
) -> Result<String, RenderError> {
    match value {
        Value::Null => Ok("null".to_string()),
        Value::Bool(_) => Ok("bool".to_string()),
        Value::String(_) => Ok("string".to_string()),
        Value::Array(_) => Ok("array".to_string()),
        Value::Object(_) => Ok("object".to_string()),
        Value::Number(number) if number.is_u64() => {
            get_numeric_rendered_type(schema.as_schema_object(), "uint")
        }
        Value::Number(number) if number.is_i64() => {
            get_numeric_rendered_type(schema.as_schema_object(), "int")
        }
        Value::Number(_) => get_numeric_rendered_type(schema.as_schema_object(), "float"),
    }
}

fn render_schema_description<T: QueryableSchema>(
    schema: &T,
) -> Result<Option<String>, RenderError> {
    let maybe_title = schema.title();
    let maybe_description = schema.description();

    match (maybe_title, maybe_description) {
        (Some(_title), None) => Err(RenderError::Failed {
            reason: "a schema should never have a title without a description".into(),
        }),
        (None, None) => Ok(None),
        (None, Some(description)) => Ok(Some(description.trim().to_string())),
        (Some(title), Some(description)) => {
            let concatenated = format!("{title}\n\n{description}");
            Ok(Some(concatenated.trim().to_string()))
        }
    }
}

fn render_union_schema<T: QueryableSchema>(
    querier: &SchemaQuerier,
    schema: &T,
    subschemas: Vec<SimpleSchema<'_>>,
    data: &mut RenderData,
) -> Result<(), RenderError> {
    let schema_object = schema.as_schema_object();

    if schema_object.object.is_some() {
        render_object_schema(querier, schema_object, data)?;
    }

    if schema_object.array.is_some() {
        render_array_schema(querier, schema_object, data)?;
    }

    let mut rendered_variants = Vec::new();

    for subschema in subschemas {
        rendered_variants.push(SchemaRenderer::new(querier, subschema).render()?);
    }

    if try_render_object_over_array_union(&rendered_variants, data)? {
        return Ok(());
    }

    if try_render_discriminated_object_union(&rendered_variants, data)? {
        return Ok(());
    }

    for rendered in rendered_variants {
        data.merge(rendered);
    }

    Ok(())
}

fn render_typed_schema<T: QueryableSchema>(
    querier: &SchemaQuerier,
    schema: &T,
    instance_types: OneOrMany<InstanceType>,
    data: &mut RenderData,
) -> Result<(), RenderError> {
    match instance_types {
        OneOrMany::One(instance_type) => {
            render_single_instance_type(querier, schema.as_schema_object(), &instance_type, data)?;
        }
        OneOrMany::Many(instance_types) => {
            for instance_type in instance_types {
                if instance_type == InstanceType::Null {
                    continue;
                }

                let mut rendered = RenderData::default();
                render_single_instance_type(
                    querier,
                    schema.as_schema_object(),
                    &instance_type,
                    &mut rendered,
                )?;
                data.merge(rendered);
            }
        }
    }

    Ok(())
}

fn render_single_instance_type(
    querier: &SchemaQuerier,
    schema: &SchemaObject,
    instance_type: &InstanceType,
    data: &mut RenderData,
) -> Result<(), RenderError> {
    match instance_type {
        InstanceType::Null => {
            data.write("/type/null", Map::<String, Value>::new());
        }
        InstanceType::Boolean => {
            data.write("/type/bool", Map::<String, Value>::new());
        }
        InstanceType::Object => {
            render_object_schema(querier, schema, data)?;
        }
        InstanceType::Array => {
            render_array_schema(querier, schema, data)?;
        }
        InstanceType::Number => {
            let numeric_type = get_numeric_rendered_type(schema, "float")?;
            data.write(
                format!("/type/{numeric_type}").as_str(),
                Map::<String, Value>::new(),
            );
        }
        InstanceType::String => {
            data.write("/type/string", Map::<String, Value>::new());
        }
        InstanceType::Integer => {
            let numeric_type = get_numeric_rendered_type(schema, "int")?;
            data.write(
                format!("/type/{numeric_type}").as_str(),
                Map::<String, Value>::new(),
            );
        }
    }

    Ok(())
}

fn get_numeric_rendered_type(schema: &SchemaObject, fallback: &str) -> Result<String, RenderError> {
    match schema.get_attribute(constants::DOCS_META_NUMERIC_TYPE)? {
        Some(CustomAttribute::KeyValue { value, .. }) => match value {
            Value::String(value) => Ok(value),
            _ => Ok(fallback.to_string()),
        },
        _ => Ok(fallback.to_string()),
    }
}

fn render_object_schema(
    querier: &SchemaQuerier,
    schema: &SchemaObject,
    data: &mut RenderData,
) -> Result<(), RenderError> {
    data.write("/type/object", Map::<String, Value>::new());

    let Some(object_validation) = schema.object.as_ref() else {
        return Ok(());
    };

    for (property_name, property_schema) in &object_validation.properties {
        let mut rendered_property =
            SchemaRenderer::new(querier, SimpleSchema::from_schema(property_schema)).render()?;
        let required = is_required_property(object_validation, property_name, property_schema)?;
        rendered_property.write("/required", required);
        normalize_rendered_property(&mut rendered_property.root);

        data.write(
            format!("/type/object/options/{property_name}").as_str(),
            rendered_property.root,
        );
    }

    for (_, property_schema) in &object_validation.pattern_properties {
        let mut rendered_property =
            SchemaRenderer::new(querier, SimpleSchema::from_schema(property_schema)).render()?;
        rendered_property.write("/required", true);
        normalize_rendered_property(&mut rendered_property.root);

        data.write("/type/object/options/*", rendered_property.root);
    }

    if let Some(additional_properties) = object_validation.additional_properties.as_deref() {
        let mut rendered_property =
            SchemaRenderer::new(querier, SimpleSchema::from_schema(additional_properties))
                .render()?;
        rendered_property.write("/required", true);
        normalize_rendered_property(&mut rendered_property.root);

        data.write("/type/object/options/*", rendered_property.root);
    }

    Ok(())
}

fn render_array_schema(
    querier: &SchemaQuerier,
    schema: &SchemaObject,
    data: &mut RenderData,
) -> Result<(), RenderError> {
    data.write("/type/array", Map::<String, Value>::new());

    let Some(array_validation) = schema.array.as_ref() else {
        return Ok(());
    };

    let Some(items) = array_validation.items.as_ref() else {
        return Ok(());
    };

    let rendered_items = match items {
        SingleOrVec::Single(item_schema) => Some(
            SchemaRenderer::new(querier, SimpleSchema::from_schema(item_schema.as_ref()))
                .render()?,
        ),
        SingleOrVec::Vec(item_schemas) => {
            let mut merged: Option<RenderData> = None;

            for item_schema in item_schemas {
                let rendered = SchemaRenderer::new(querier, SimpleSchema::from_schema(item_schema))
                    .render()?;

                match merged.as_mut() {
                    Some(existing) => existing.merge(rendered),
                    None => merged = Some(rendered),
                }
            }

            merged
        }
    };

    if let Some(rendered_items) = rendered_items {
        data.write("/type/array/items", rendered_items.root);
    }

    Ok(())
}

fn is_required_property(
    object_validation: &ObjectValidation,
    property_name: &str,
    property_schema: &Schema,
) -> Result<bool, RenderError> {
    if schema_has_flag_attribute(property_schema, constants::DOCS_META_REQUIRED)? {
        return Ok(true);
    }

    if schema_has_flag_attribute(property_schema, constants::DOCS_META_OPTIONAL)? {
        return Ok(false);
    }

    Ok(object_validation.required.contains(property_name))
}

fn schema_has_flag_attribute(schema: &Schema, key: &str) -> Result<bool, RenderError> {
    match schema {
        Schema::Bool(_) => Ok(false),
        Schema::Object(schema_object) => match schema_object.has_flag_attribute(key) {
            Ok(value) => Ok(value),
            Err(QueryError::AttributeNotFlag) => Ok(false),
            Err(error) => Err(error.into()),
        },
    }
}

fn queryable_has_flag_attribute<T: QueryableSchema>(
    schema: &T,
    key: &str,
) -> Result<bool, RenderError> {
    match schema.has_flag_attribute(key) {
        Ok(value) => Ok(value),
        Err(QueryError::AttributeNotFlag) => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn try_render_object_over_array_union(
    rendered_variants: &[RenderData],
    data: &mut RenderData,
) -> Result<bool, RenderError> {
    let object_variants = rendered_variants
        .iter()
        .filter(|rendered| get_object_options_from_rendered(rendered).is_some())
        .collect::<Vec<_>>();

    let array_variants = rendered_variants
        .iter()
        .filter(|rendered| get_array_item_object_options_from_rendered(rendered).is_some())
        .collect::<Vec<_>>();

    if object_variants.len() == 1 && !array_variants.is_empty() {
        data.merge(RenderData::from_value(object_variants[0].root.clone()));
        return Ok(true);
    }

    Ok(false)
}

fn try_render_discriminated_object_union(
    rendered_variants: &[RenderData],
    data: &mut RenderData,
) -> Result<bool, RenderError> {
    let mut option_maps: Vec<&Map<String, Value>> = Vec::new();

    for rendered in rendered_variants {
        let Some(options) = get_object_options_from_rendered(rendered) else {
            return Ok(false);
        };
        option_maps.push(options);
    }

    let Some(discriminator) = find_discriminator_key(&option_maps) else {
        return Ok(false);
    };

    let mut merged_options = get_object_options_from_rendered(data)
        .cloned()
        .unwrap_or_default();

    let existing_discriminator = merged_options.remove(&discriminator);

    let discriminator_variants = option_maps
        .iter()
        .filter_map(|options| options.get(&discriminator).cloned())
        .collect::<Vec<_>>();

    if discriminator_variants.is_empty() {
        return Ok(false);
    }

    let mut discriminator_value = merge_discriminator_property(
        discriminator.as_str(),
        existing_discriminator,
        &discriminator_variants,
    )?;
    normalize_rendered_property(&mut discriminator_value);
    merged_options.insert(discriminator.clone(), discriminator_value);

    let mut property_names = Vec::new();

    for options in &option_maps {
        for property_name in options.keys() {
            if property_name == &discriminator {
                continue;
            }
            if !property_names.contains(property_name) {
                property_names.push(property_name.clone());
            }
        }
    }

    for property_name in property_names {
        let existing_value = merged_options.remove(&property_name);

        let mut present = Vec::new();

        for options in &option_maps {
            let Some(discriminator_property) = options.get(&discriminator) else {
                continue;
            };
            let discriminator_values = collect_discriminator_values(discriminator_property);

            let Some(value) = options.get(&property_name) else {
                continue;
            };

            present.push((discriminator_values, value));
        }

        if present.is_empty() {
            if let Some(existing_value) = existing_value {
                merged_options.insert(property_name, existing_value);
            }
            continue;
        }

        let present_in_all = present.len() == option_maps.len();

        let mut rendered_property = existing_value.unwrap_or_else(|| Value::Object(Map::new()));

        for (_, value) in &present {
            rendered_property =
                merge_rendered_property_values(Some(rendered_property), (*value).clone());
        }

        if present_in_all {
            if let Some(object) = rendered_property.as_object_mut() {
                object.remove("relevant_when");
            }
        } else {
            if let Some(object) = rendered_property.as_object_mut() {
                object.insert("required".to_string(), Value::Bool(false));
            }

            let mut conditions = Vec::new();

            for (values, _) in &present {
                for value in distinct_discriminator_values(values.clone()) {
                    let condition = discriminator_condition(&discriminator, &value);
                    if !conditions.contains(&condition) {
                        conditions.push(condition);
                    }
                }
            }

            if !conditions.is_empty() {
                set_relevant_when(&mut rendered_property, &conditions.join(" || "));
            }
        }

        normalize_rendered_property(&mut rendered_property);
        merged_options.insert(property_name, rendered_property);
    }

    data.write("/type/object", Map::<String, Value>::new());

    for (property_name, value) in merged_options {
        data.write(
            format!("/type/object/options/{property_name}").as_str(),
            value,
        );
    }

    Ok(true)
}

fn normalize_rendered_property(value: &mut Value) {
    let Some(root) = value.as_object_mut() else {
        return;
    };

    let has_description = root.get("description").is_some();
    let mut description_to_set: Option<String> = None;

    let Some(type_value) = root.get_mut("type") else {
        return;
    };

    let Some(type_map) = type_value.as_object_mut() else {
        return;
    };

    let Some(string_value) = type_map.get_mut("string") else {
        if let Some(description) = description_to_set {
            root.insert("description".to_string(), Value::String(description));
        }
        return;
    };

    let Some(string_map) = string_value.as_object_mut() else {
        if let Some(description) = description_to_set {
            root.insert("description".to_string(), Value::String(description));
        }
        return;
    };

    let single_enum = string_map
        .get("enum")
        .and_then(Value::as_object)
        .and_then(|enum_map| {
            if enum_map.len() != 1 {
                return None;
            }

            enum_map
                .iter()
                .next()
                .map(|(const_value, enum_description)| {
                    (
                        const_value.clone(),
                        enum_description.as_str().map(str::to_string),
                    )
                })
        });

    if let Some((const_value, enum_description)) = single_enum {
        string_map.remove("enum");
        string_map.insert("const".to_string(), Value::String(const_value));

        if !has_description {
            if let Some(enum_description) = enum_description {
                if !enum_description.is_empty() {
                    description_to_set = Some(enum_description);
                }
            }
        }
    }

    if string_map.contains_key("const") {
        string_map.remove("default");
    }

    if let Some(description) = description_to_set {
        root.insert("description".to_string(), Value::String(description));
    }
}

fn collect_schema_examples<T: QueryableSchema>(schema: &T) -> Vec<Value> {
    let mut examples = Vec::new();

    if let Some(metadata) = schema.as_schema_object().metadata.as_ref() {
        for example in &metadata.examples {
            if !examples.contains(example) {
                examples.push(example.clone());
            }
        }
    }

    if let Some(attrs) = schema.get_attributes("docs::examples") {
        match attrs {
            OneOrMany::One(attr) => {
                if let CustomAttribute::KeyValue { value, .. } = attr {
                    if !examples.contains(&value) {
                        examples.push(value);
                    }
                }
            }
            OneOrMany::Many(attrs) => {
                for attr in attrs {
                    if let CustomAttribute::KeyValue { value, .. } = attr {
                        if !examples.contains(&value) {
                            examples.push(value);
                        }
                    }
                }
            }
        }
    }

    examples
}

fn merge_rendered_property_values(existing: Option<Value>, next: Value) -> Value {
    match existing {
        Some(existing) => {
            let mut rendered = RenderData::from_value(existing);
            rendered.merge(RenderData::from_value(next));
            rendered.into_value()
        }
        None => next,
    }
}

fn merge_discriminator_property(
    key: &str,
    existing: Option<Value>,
    variants: &[Value],
) -> Result<Value, RenderError> {
    let mut base = existing.unwrap_or_else(|| Value::Object(Map::new()));

    remove_const_string_value(&mut base);

    for variant in variants {
        let mut stripped = variant.clone();
        remove_const_string_value(&mut stripped);
        base = merge_rendered_property_values(Some(base), stripped);
    }

    let existing_description = get_property_description(&base);
    let default_value = get_default_string_value(&base);

    let mut enum_values = Map::new();
    let mut variant_descriptions = Vec::new();

    for variant in variants {
        if let Some(const_value) = get_const_string_value(variant) {
            if let Some(description) = variant.get("description").and_then(Value::as_str) {
                variant_descriptions.push(description.to_string());
                enum_values.insert(const_value, Value::String(description.to_string()));
            } else {
                enum_values.insert(const_value, Value::String(String::new()));
            }
        }
    }

    let mut rendered = RenderData::from_value(base);
    rendered.write("/type/string", Map::<String, Value>::new());
    rendered.write("/type/string/enum", enum_values);

    if let Some(default_value) = default_value {
        rendered.write("/type/string/default", default_value);
    }

    if let Some(description) = existing_description
        .or_else(|| select_discriminator_description(key, &variant_descriptions))
    {
        rendered.write("/description", description);
    }

    let mut value = rendered.into_value();
    normalize_rendered_property(&mut value);

    Ok(value)
}

fn get_object_options_from_rendered(rendered: &RenderData) -> Option<&Map<String, Value>> {
    rendered
        .root
        .get("type")?
        .get("object")?
        .get("options")?
        .as_object()
}

fn get_array_item_object_options_from_rendered(
    rendered: &RenderData,
) -> Option<&Map<String, Value>> {
    rendered
        .root
        .get("type")?
        .get("array")?
        .get("items")?
        .get("type")?
        .get("object")?
        .get("options")?
        .as_object()
}

fn find_discriminator_key(option_maps: &[&Map<String, Value>]) -> Option<String> {
    let first = option_maps.first()?;

    for key in first.keys() {
        let mut seen = Vec::new();
        let mut distinct_count = 0;
        let mut ok = true;

        for options in option_maps {
            let Some(value) = options.get(key) else {
                ok = false;
                break;
            };

            let values = collect_discriminator_values(value);

            if values.is_empty() {
                ok = false;
                break;
            }

            let values = distinct_discriminator_values(values);

            for value in values {
                if seen.contains(&value) {
                    ok = false;
                    break;
                }

                seen.push(value);
                distinct_count += 1;
            }

            if !ok {
                break;
            }
        }

        if ok && distinct_count >= 2 {
            return Some(key.clone());
        }
    }

    None
}

fn collect_discriminator_values(value: &Value) -> Vec<String> {
    let Some(type_object) = value.get("type").and_then(Value::as_object) else {
        return Vec::new();
    };

    let Some(string_object) = type_object.get("string").and_then(Value::as_object) else {
        return Vec::new();
    };

    if let Some(const_value) = string_object.get("const").and_then(Value::as_str) {
        return vec![const_value.to_string()];
    }

    if let Some(enum_object) = string_object.get("enum").and_then(Value::as_object) {
        return enum_object.keys().cloned().collect();
    }

    Vec::new()
}

fn distinct_discriminator_values(values: Vec<String>) -> Vec<String> {
    let mut distinct = Vec::new();

    for value in values {
        if !distinct.contains(&value) {
            distinct.push(value);
        }
    }

    distinct
}

fn discriminator_condition(key: &str, value: &str) -> String {
    let escaped = value.replace('\\', "\\\\").replace('"', "\\\"");
    format!(r#"{key} = "{escaped}""#)
}

fn get_const_string_value(value: &Value) -> Option<String> {
    value
        .get("type")
        .and_then(Value::as_object)
        .and_then(|type_object| type_object.get("string"))
        .and_then(Value::as_object)
        .and_then(|string_object| string_object.get("const"))
        .and_then(Value::as_str)
        .map(str::to_owned)
}

fn get_default_string_value(value: &Value) -> Option<String> {
    value
        .get("type")
        .and_then(Value::as_object)
        .and_then(|type_object| type_object.get("string"))
        .and_then(Value::as_object)
        .and_then(|string_object| string_object.get("default"))
        .and_then(Value::as_str)
        .map(str::to_owned)
}

fn get_property_description(value: &Value) -> Option<String> {
    value
        .get("description")
        .and_then(Value::as_str)
        .map(str::to_owned)
}

fn remove_const_string_value(value: &mut Value) {
    let Some(type_object) = value.get_mut("type").and_then(Value::as_object_mut) else {
        return;
    };

    let Some(string_object) = type_object.get_mut("string").and_then(Value::as_object_mut) else {
        return;
    };

    string_object.remove("const");
}

fn set_relevant_when(value: &mut Value, condition: &str) {
    let Some(object) = value.as_object_mut() else {
        return;
    };

    object.insert(
        "relevant_when".to_string(),
        Value::String(condition.to_string()),
    );
    object.insert("required".to_string(), Value::Bool(false));
}

fn select_discriminator_description(key: &str, descriptions: &[String]) -> Option<String> {
    let mut unique = Vec::new();

    for description in descriptions {
        if description.is_empty() {
            continue;
        }

        if !unique.iter().any(|existing| existing == description) {
            unique.push(description.clone());
        }
    }

    if unique.is_empty() {
        return match key {
            "codec" => Some("The codec to use for encoding events.".to_string()),
            "type" => Some("The type to use.".to_string()),
            _ => None,
        };
    }

    if unique.len() == 1 {
        return unique.into_iter().next();
    }

    match key {
        "codec" => Some("The codec to use for encoding events.".to_string()),
        "type" => Some("The type to use.".to_string()),
        _ => None,
    }
}

fn get_primary_rendered_type(data: &RenderData) -> Option<String> {
    let type_object = data.root.get("type").and_then(Value::as_object)?;

    let mut candidates = Vec::new();

    for (type_name, type_value) in type_object {
        if type_name == "null" {
            continue;
        }

        if type_name == "object"
            && type_value
                .as_object()
                .map(|object_map| object_map.is_empty())
                .unwrap_or(false)
        {
            continue;
        }

        candidates.push(type_name.clone());
    }

    if candidates.len() == 1 {
        return candidates.into_iter().next();
    }

    if candidates.is_empty() && type_object.len() == 1 {
        return type_object.keys().next().cloned();
    }

    None
}
