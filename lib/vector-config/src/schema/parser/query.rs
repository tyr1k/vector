use std::{fs::File, io::BufReader, path::Path, sync::OnceLock};

use serde_json::Value;
use snafu::Snafu;
use vector_config_common::{
    attributes::CustomAttribute,
    constants,
    schema::{InstanceType, RootSchema, Schema, SchemaObject, SingleOrVec},
};

#[derive(Debug, Snafu)]
#[snafu(module, context(suffix(false)))]
pub enum QueryError {
    #[snafu(display("I/O error during opening schema: {source}"), context(false))]
    Io { source: std::io::Error },

    #[snafu(display("deserialization failed: {source}"), context(false))]
    Deserialization { source: serde_json::Error },

    #[snafu(display("no schemas matched the query"))]
    NoMatches,

    #[snafu(display("multiple schemas matched the query ({len})"))]
    MultipleMatches { len: usize },

    #[snafu(display("found matching attribute but was not a flag"))]
    AttributeNotFlag,

    #[snafu(display(
        "found matching attribute but expected single value; multiple values present"
    ))]
    AttributeMultipleValues,
}

pub struct SchemaQuerier {
    schema: RootSchema,
}

impl SchemaQuerier {
    pub fn from_schema<P: AsRef<Path>>(schema_path: P) -> Result<Self, QueryError> {
        let reader = File::open(schema_path).map(BufReader::new)?;
        let schema = serde_json::from_reader(reader)?;

        Ok(Self { schema })
    }

    pub fn resolve_ref(&self, reference: &str) -> Result<SimpleSchema<'_>, QueryError> {
        let key = reference
            .strip_prefix("#/definitions/")
            .or_else(|| reference.strip_prefix("#/$defs/"))
            .ok_or(QueryError::NoMatches)?;

        let schema = self
            .schema
            .definitions
            .get(key)
            .ok_or(QueryError::NoMatches)?;

        Ok(schema_to_simple_schema(schema))
    }

    pub fn query(&self) -> SchemaQueryBuilder<'_> {
        SchemaQueryBuilder::from_schema(&self.schema)
    }
}

pub struct SchemaQueryBuilder<'a> {
    schema: &'a RootSchema,
    attributes: Vec<CustomAttribute>,
}

impl<'a> SchemaQueryBuilder<'a> {
    fn from_schema(schema: &'a RootSchema) -> Self {
        Self {
            schema,
            attributes: Vec::new(),
        }
    }

    pub fn with_custom_attribute_kv<K, V>(mut self, key: K, value: V) -> Self
    where
        K: Into<String>,
        V: Into<Value>,
    {
        self.attributes.push(CustomAttribute::KeyValue {
            key: key.into(),
            value: value.into(),
        });
        self
    }

    pub fn run(self) -> Vec<SimpleSchema<'a>> {
        let mut matches = Vec::new();

        'schema: for schema_definition in self.schema.definitions.values() {
            match schema_definition {
                Schema::Bool(_) => continue,
                Schema::Object(schema_object) => {
                    let has_attribute_matchers = !self.attributes.is_empty();
                    let schema_metadata = schema_object.extensions.get(constants::METADATA);
                    if has_attribute_matchers && schema_metadata.is_none() {
                        continue 'schema;
                    }

                    if let Some(Value::Object(schema_attributes)) = schema_metadata {
                        for self_attribute in &self.attributes {
                            let attr_matched = match self_attribute {
                                CustomAttribute::Flag(key) => schema_attributes
                                    .get(key)
                                    .is_some_and(|value| matches!(value, Value::Bool(true))),
                                CustomAttribute::KeyValue {
                                    key,
                                    value: attr_value,
                                } => schema_attributes.get(key).is_some_and(|value| match value {
                                    Value::String(schema_attr_value) => {
                                        schema_attr_value == attr_value
                                    }
                                    Value::Array(schema_attr_values) => {
                                        schema_attr_values.iter().any(|value| value == attr_value)
                                    }
                                    schema_attr_value => schema_attr_value == attr_value,
                                }),
                            };

                            if !attr_matched {
                                continue 'schema;
                            }
                        }
                    }

                    matches.push(schema_object.into());
                }
            }
        }

        matches
    }

    pub fn run_single(self) -> Result<SimpleSchema<'a>, QueryError> {
        let mut matches = self.run();

        match matches.len() {
            0 => Err(QueryError::NoMatches),
            1 => Ok(matches.remove(0)),
            len => Err(QueryError::MultipleMatches { len }),
        }
    }
}

pub enum OneOrMany<T> {
    One(T),
    Many(Vec<T>),
}

pub enum SchemaType<'a> {
    AllOf(Vec<SimpleSchema<'a>>),
    OneOf(Vec<SimpleSchema<'a>>),
    AnyOf(Vec<SimpleSchema<'a>>),
    Constant(&'a Value),
    Enum(&'a Vec<Value>),
    Typed(OneOrMany<InstanceType>),
}

pub trait QueryableSchema {
    fn schema_type(&self) -> SchemaType<'_>;
    fn description(&self) -> Option<&str>;
    fn title(&self) -> Option<&str>;
    fn get_attributes(&self, key: &str) -> Option<OneOrMany<CustomAttribute>>;
    fn get_attribute(&self, key: &str) -> Result<Option<CustomAttribute>, QueryError>;
    fn has_flag_attribute(&self, key: &str) -> Result<bool, QueryError>;
    fn as_schema_object(&self) -> &SchemaObject;

    fn reference(&self) -> Option<&str> {
        self.as_schema_object().reference.as_deref()
    }
}

impl<T> QueryableSchema for &T
where
    T: QueryableSchema,
{
    fn schema_type(&self) -> SchemaType<'_> {
        (*self).schema_type()
    }

    fn description(&self) -> Option<&str> {
        (*self).description()
    }

    fn title(&self) -> Option<&str> {
        (*self).title()
    }

    fn get_attributes(&self, key: &str) -> Option<OneOrMany<CustomAttribute>> {
        (*self).get_attributes(key)
    }

    fn get_attribute(&self, key: &str) -> Result<Option<CustomAttribute>, QueryError> {
        (*self).get_attribute(key)
    }

    fn has_flag_attribute(&self, key: &str) -> Result<bool, QueryError> {
        (*self).has_flag_attribute(key)
    }

    fn as_schema_object(&self) -> &SchemaObject {
        (*self).as_schema_object()
    }
}

impl QueryableSchema for &SchemaObject {
    fn schema_type(&self) -> SchemaType<'_> {
        if let Some(subschemas) = self.subschemas.as_ref() {
            if let Some(all_of) = subschemas.all_of.as_ref() {
                return SchemaType::AllOf(all_of.iter().map(schema_to_simple_schema).collect());
            } else if let Some(one_of) = subschemas.one_of.as_ref() {
                return SchemaType::OneOf(one_of.iter().map(schema_to_simple_schema).collect());
            } else if let Some(any_of) = subschemas.any_of.as_ref() {
                return SchemaType::AnyOf(any_of.iter().map(schema_to_simple_schema).collect());
            } else {
                panic!(
                    "Encountered schema with subschema validation that wasn't one of the supported types: allOf, oneOf, anyOf."
                );
            }
        }

        if let Some(instance_types) = self.instance_type.as_ref() {
            return match instance_types {
                SingleOrVec::Single(single) => SchemaType::Typed(OneOrMany::One(*single.clone())),
                SingleOrVec::Vec(many) => SchemaType::Typed(OneOrMany::Many(many.clone())),
            };
        }

        if let Some(const_value) = self.const_value.as_ref() {
            return SchemaType::Constant(const_value);
        }

        if let Some(enum_values) = self.enum_values.as_ref() {
            return SchemaType::Enum(enum_values);
        }

        panic!("Schema type was not able to be detected!");
    }

    fn description(&self) -> Option<&str> {
        self.metadata
            .as_ref()
            .and_then(|metadata| metadata.description.as_deref())
    }

    fn title(&self) -> Option<&str> {
        self.metadata
            .as_ref()
            .and_then(|metadata| metadata.title.as_deref())
    }

    fn get_attributes(&self, key: &str) -> Option<OneOrMany<CustomAttribute>> {
        self.extensions
            .get(constants::METADATA)
            .map(|metadata| match metadata {
                Value::Object(attributes) => attributes,
                _ => panic!("Found metadata extension in schema that was not of type 'object'."),
            })
            .and_then(|attributes| attributes.get(key))
            .and_then(|attribute| match attribute {
                Value::Bool(true) => Some(OneOrMany::One(CustomAttribute::flag(key))),
                Value::Bool(false) => None,
                Value::String(s) => Some(OneOrMany::One(CustomAttribute::kv(key, s))),
                Value::Array(values) => Some(OneOrMany::Many(
                    values
                        .iter()
                        .cloned()
                        .map(|value| CustomAttribute::kv(key, value))
                        .collect(),
                )),
                value => Some(OneOrMany::One(CustomAttribute::kv(key, value.clone()))),
            })
    }

    fn get_attribute(&self, key: &str) -> Result<Option<CustomAttribute>, QueryError> {
        self.get_attributes(key)
            .map(|attrs| match attrs {
                OneOrMany::One(attr) => Ok(attr),
                OneOrMany::Many(_) => Err(QueryError::AttributeMultipleValues),
            })
            .transpose()
    }

    fn has_flag_attribute(&self, key: &str) -> Result<bool, QueryError> {
        self.get_attribute(key)
            .and_then(|maybe_attr| match maybe_attr {
                None => Ok(false),
                Some(attr) => {
                    if attr.is_flag() {
                        Ok(true)
                    } else {
                        Err(QueryError::AttributeNotFlag)
                    }
                }
            })
    }

    fn as_schema_object(&self) -> &SchemaObject {
        self
    }
}

pub struct SimpleSchema<'a> {
    schema: &'a SchemaObject,
}

impl<'a> SimpleSchema<'a> {
    pub fn from_schema(schema: &'a Schema) -> Self {
        schema_to_simple_schema(schema)
    }

    pub fn into_inner(self) -> &'a SchemaObject {
        self.schema
    }
}

impl<'a> From<&'a SchemaObject> for SimpleSchema<'a> {
    fn from(schema: &'a SchemaObject) -> Self {
        Self { schema }
    }
}

impl QueryableSchema for SimpleSchema<'_> {
    fn schema_type(&self) -> SchemaType<'_> {
        self.schema.schema_type()
    }

    fn description(&self) -> Option<&str> {
        self.schema.description()
    }

    fn title(&self) -> Option<&str> {
        self.schema.title()
    }

    fn get_attributes(&self, key: &str) -> Option<OneOrMany<CustomAttribute>> {
        self.schema.get_attributes(key)
    }

    fn get_attribute(&self, key: &str) -> Result<Option<CustomAttribute>, QueryError> {
        self.schema.get_attribute(key)
    }

    fn has_flag_attribute(&self, key: &str) -> Result<bool, QueryError> {
        self.schema.has_flag_attribute(key)
    }

    fn as_schema_object(&self) -> &SchemaObject {
        self.schema
    }
}

fn schema_to_simple_schema(schema: &Schema) -> SimpleSchema<'_> {
    static TRUE_SCHEMA_OBJECT: OnceLock<SchemaObject> = OnceLock::new();
    static FALSE_SCHEMA_OBJECT: OnceLock<SchemaObject> = OnceLock::new();

    let schema_object = match schema {
        Schema::Bool(boolean) => {
            if *boolean {
                TRUE_SCHEMA_OBJECT.get_or_init(|| Schema::Bool(true).into_object())
            } else {
                FALSE_SCHEMA_OBJECT.get_or_init(|| Schema::Bool(false).into_object())
            }
        }
        Schema::Object(object) => object,
    };

    SimpleSchema {
        schema: schema_object,
    }
}
